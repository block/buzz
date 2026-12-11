----------------------- MODULE GitDiscussionAudience -----------------------
(***************************************************************************)
(* Who may see repository metadata and discussions (NIP-34 events,         *)
(* threaded kind:1 / kind:1111 replies, assignments, reactions, deletions) *)
(* across ingest stamping, rolling upgrades, channel privacy flips,        *)
(* membership eviction, credential channel bounds, and Git-only grants.    *)
(*                                                                         *)
(*   ingest / legacy write ──► three-state coord:                          *)
(*                             Resolved(r) | Unresolved | NotRepo          *)
(*                             (no default to chat; NULL = Unresolved)     *)
(*                                    │                                    *)
(*                                    ▼                                    *)
(*   Deliver(e, u, path)   ──► resolves Unresolved on read from parent     *)
(*   path \in {live, req,      (without mutating stored coord), then       *)
(*             search, count}  checks current repo binding, channel        *)
(*                             visibility, active channel membership,      *)
(*                             and credential channel scope.               *)
(*                             Git grants confer no discussion audience.   *)
(*                                                                         *)
(* Standalone specification for PR 1: does not EXTENDS GitGovernance so    *)
(* PRs 3, 5 and 6 never collide with it.  Git grants are modeled as an     *)
(* abstract relation `GitGrant` because PR 1's claim holds for any grant   *)
(* level.                                                                  *)
(*                                                                         *)
(* Two halves, matching GitGovernance.tla: the relay's evaluator (with     *)
(* Faults enabling one seeded defect at a time), then the five promises    *)
(* restated directly from ground truth without calling the evaluator.      *)
(***************************************************************************)
EXTENDS FiniteSets

CONSTANTS
    Readers,       \* authenticated readers (keys)
    Channels,      \* channels a repo can be bound to
    Repos,         \* repositories
    Events,        \* events that may be ingested
    EventKind,     \* EventKind[e] \in {"nip34", "reply", "ordinary", "ambiguous"}
    Parent,        \* Parent[e] \in Events \cup {None}
    OwnRepo,       \* OwnRepo[e] \in Repos \cup {None}: authoritative repo for nip34 roots
    ClaimedRepo,   \* ClaimedRepo[e] \in Repos \cup {None}: self-asserted `a` tag (for fault)
    CredScope,     \* CredScope[u] \subseteq Channels: credential channel restriction
    GitGrant,      \* GitGrant \subseteq Readers \X Repos: abstract Git-only grants
    InitBind,      \* InitBind[r] \in Channels \cup {None, Missing}
    InitPrivate,   \* InitPrivate[ch] \in BOOLEAN
    InitMember,    \* InitMember[ch] \subseteq Readers
    InitLiveSubs,  \* InitLiveSubs \subseteq Readers: readers already subscribed at Init
    AllowLegacy,   \* BOOLEAN: enable old-relay writes (Unresolved on disk)
    AllowGoPrivate,\* BOOLEAN: enable open -> private flips
    AllowEvict,    \* BOOLEAN: enable membership removal + eviction
    AllowAdmit,    \* BOOLEAN: enable explicit re-admission after eviction
    AllowBindMiss, \* BOOLEAN: enable repo binding to a missing/deleted channel
    AllowPaths,    \* subset of {"live", "req", "search", "count"}
    None,          \* sentinel for absent parent / unbound foreign repo
    Missing,       \* sentinel for deleted/missing bound channel (fail closed)
    Faults         \* subset of seeded fault names

Paths == {"live", "req", "search", "count"}

\* Three-state coordinate representation (no nullable-defaults-to-chat).
Unresolved  == [tag |-> "unresolved"]
NotRepo     == [tag |-> "not_repo"]
Resolved(r) == [tag |-> "resolved", repo |-> r]

CoordValues == {Unresolved, NotRepo} \cup {Resolved(r) : r \in Repos}

IsResolved(c) == c.tag = "resolved"
RepoOf(c)     == c.repo

VARIABLES
    stored,        \* subset of Events persisted in the event store
    coord,         \* [Events -> CoordValues]: stored stamp (Unresolved before ingest / legacy / orphan)
    bind,          \* [Repos -> Channels \cup {None, Missing}]: current repo channel binding
    isPrivate,     \* [Channels -> BOOLEAN]: current channel visibility
    member,        \* [Channels -> SUBSET Readers]: current active channel membership with read authority (a writer is not a member)
    evicted,       \* subset of Readers \X Channels: evicted readers not yet re-admitted
    liveSubs,      \* subset of Readers with an open global subscription
    liveSnapshot,  \* [Readers -> SUBSET Channels]: channels readable at subscribe (fault-only)
    stampAudience, \* [Events -> SUBSET Readers]: readers in audience at stamp time (fault-only)
    act            \* last action record, for action-property specification

vars == <<stored, coord, bind, isPrivate, member, evicted, liveSubs,
          liveSnapshot, stampAudience, act>>

\* ---------------------------------------------------------------------------
\* Ground truth (used by the promises at the bottom without the evaluator)
\* ---------------------------------------------------------------------------

\* Ground-truth audience rule, restated directly from raw state variables
\* without calling the relay's evaluator (`InAudience` / `AllowDeliver`).
\*
\* Explicit audience decisions (matching `git_visibility.rs::push_bindings` /
\* `push_required_channels`):
\*   - bind[r] = None    : an unbound NIP-34 repository (no `buzz-channel`
\*                         binding) is intentionally community-public.
\*   - bind[r] = Missing : a bound repository whose channel is missing or
\*                         deleted fails closed (nobody may read it).
\*   - bind[r] \in Channels: open channel is readable by anyone; private
\*                         channel requires active membership AND credential
\*                         channel scope. Git grants are intentionally absent.
SpecAudience(u, r) ==
    CASE bind[r] = None    -> TRUE
      [] bind[r] = Missing -> FALSE
      [] OTHER ->
          LET ch == bind[r]
          IN  ~isPrivate[ch] \/ (u \in member[ch] /\ ch \in CredScope[u])

\* Ground-truth coordinate of a stored event from the immutable event graph
\* alone (independent of what the relay wrote to coord[e]).
TrueCoord(e) ==
    IF e \notin stored THEN Unresolved
    ELSE CASE EventKind[e] = "ordinary"  -> NotRepo
           [] EventKind[e] = "ambiguous" -> Unresolved
           [] EventKind[e] = "nip34"     ->
                 IF OwnRepo[e] # None THEN Resolved(OwnRepo[e]) ELSE Unresolved
           [] EventKind[e] = "reply"     ->
                 IF Parent[e] # None /\ Parent[e] \in stored THEN
                     LET p == Parent[e]
                     IN  IF EventKind[p] = "nip34" /\ OwnRepo[p] # None
                         THEN Resolved(OwnRepo[p])
                         ELSE IF EventKind[p] = "ordinary"
                         THEN NotRepo
                         ELSE Unresolved
                 ELSE Unresolved

\* ---------------------------------------------------------------------------
\* The relay's evaluator (with Faults enabling one seeded defect at a time)
\* ---------------------------------------------------------------------------

\* Relay's current-audience evaluator (separate from SpecAudience so mutating
\* this predicate cannot silently relax the promises at the bottom).
\* Matches `git_visibility.rs`: unbound repos (None) are public; bindings to
\* missing/deleted channels (Missing) fail closed unless fault-injected.
InAudience(u, r) ==
    CASE bind[r] = None    -> TRUE
      [] bind[r] = Missing -> "bind-missing-open" \in Faults
      [] OTHER ->
          LET ch == bind[r]
          IN  ~isPrivate[ch]
              \/ (u \in member[ch]
                  /\ ("ignore-cred-scope" \in Faults \/ ch \in CredScope[u]))

\* Effective coordinate computed by the relay at read / fanout time.
\* A stamped Resolved/NotRepo row keeps its stamp; an Unresolved row
\* (orphan reply or legacy write) resolves on read from its stored parent
\* without mutating the stored stamp.
EffectiveCoord(e) ==
    IF e \notin stored THEN Unresolved
    ELSE IF coord[e] # Unresolved THEN coord[e]
    ELSE IF "read-uses-own-a-tag" \in Faults
            /\ EventKind[e] = "reply" /\ ClaimedRepo[e] # None THEN
        \* Seeded fault: read-time resolution trusts a pending reply's forged `a`
        \* tag instead of waiting for and following its stored parent (stored
        \* coord remains Unresolved).
        Resolved(ClaimedRepo[e])
    ELSE IF EventKind[e] = "reply" /\ Parent[e] # None /\ Parent[e] \in stored THEN
        LET p == Parent[e]
        IN  IF coord[p] # Unresolved THEN coord[p]
            ELSE IF EventKind[p] = "nip34" /\ OwnRepo[p] # None THEN Resolved(OwnRepo[p])
            ELSE IF EventKind[p] = "ordinary" THEN NotRepo
            ELSE Unresolved
    ELSE IF EventKind[e] = "nip34" /\ OwnRepo[e] # None THEN Resolved(OwnRepo[e])
    ELSE IF EventKind[e] = "ordinary" THEN NotRepo
    ELSE Unresolved

\* Stamp chosen at ingest by the new relay.
ClassifyAtIngest(e) ==
    CASE EventKind[e] = "ordinary"  -> NotRepo
      [] EventKind[e] = "ambiguous" -> Unresolved
      [] EventKind[e] = "nip34"     ->
            IF OwnRepo[e] # None THEN Resolved(OwnRepo[e]) ELSE Unresolved
      [] EventKind[e] = "reply"     ->
            IF Parent[e] # None /\ Parent[e] \in stored THEN
                EffectiveCoord(Parent[e])
            ELSE IF "orphan-uses-own-a-tag" \in Faults /\ ClaimedRepo[e] # None THEN
                \* Seeded fault: trust the reply's own forged `a` tag before its root exists.
                Resolved(ClaimedRepo[e])
            ELSE
                Unresolved

\* Delivery decision evaluator.
AllowDeliver(e, u, path, eff) ==
    IF eff = Unresolved THEN
        \* Seeded fault: nullable column defaults to ordinary chat.
        "unresolved-is-chat" \in Faults
    ELSE IF eff = NotRepo THEN
        TRUE
    ELSE
        LET r == RepoOf(eff)
        IN  IF "count-search-skips-audience" \in Faults /\ path \in {"req", "search", "count"} THEN
                \* Seeded fault: non-live SQL path omits only the audience predicate
                \* (keeps the eff # Unresolved guard above).
                TRUE
            ELSE IF "audience-at-stamp" \in Faults THEN
                \* Seeded fault: check audience snapshot from stamp time instead of now.
                u \in stampAudience[e]
            ELSE IF "skip-evict-on-live" \in Faults /\ path = "live" THEN
                \* Seeded fault: live fanout trusts subscribe-time membership snapshot.
                bind[r] = None \/ (bind[r] \in Channels /\ bind[r] \in liveSnapshot[u])
            ELSE IF "grant-is-audience" \in Faults THEN
                \* Seeded fault: count a Git grant as discussion audience.
                InAudience(u, r) \/ <<u, r>> \in GitGrant
            ELSE
                InAudience(u, r)

\* ---------------------------------------------------------------------------
\* Actions
\* ---------------------------------------------------------------------------

IdleAct == [kind |-> "init", event |-> None, reader |-> None, path |-> "none"]

Init ==
    /\ stored = {}
    /\ coord = [e \in Events |-> Unresolved]
    /\ bind = InitBind
    /\ isPrivate = InitPrivate
    /\ member = InitMember
    /\ evicted = {}
    /\ liveSubs = InitLiveSubs
    /\ liveSnapshot = [u \in Readers |-> {}]
    /\ stampAudience = [e \in Events |-> {}]
    /\ act = IdleAct

\* New relay ingests e and stamps its coordinate in the write transaction.
Ingest(e) ==
    /\ e \notin stored
    /\ LET c == ClassifyAtIngest(e)
           aud == IF IsResolved(c) THEN {u \in Readers : InAudience(u, RepoOf(c))}
                  ELSE IF c = NotRepo THEN Readers
                  ELSE {}
       IN  /\ stored' = stored \cup {e}
           /\ coord' = [coord EXCEPT ![e] = c]
           /\ stampAudience' = IF "audience-at-stamp" \in Faults
                               THEN [stampAudience EXCEPT ![e] = aud]
                               ELSE stampAudience
           /\ act' = [kind |-> "stamp", event |-> e, reader |-> None, path |-> "none"]
    /\ UNCHANGED <<bind, isPrivate, member, evicted, liveSubs, liveSnapshot>>

\* Old relay writes e during a rolling upgrade: additive column defaults to NULL (Unresolved).
LegacyWrite(e) ==
    /\ AllowLegacy
    /\ e \notin stored
    /\ stored' = stored \cup {e}
    /\ coord' = [coord EXCEPT ![e] = Unresolved]
    /\ act' = [kind |-> "legacy_write", event |-> e, reader |-> None, path |-> "none"]
    /\ UNCHANGED <<bind, isPrivate, member, evicted, liveSubs, liveSnapshot, stampAudience>>

\* Channel flips from open to private after events may already be stored.
GoPrivate(ch) ==
    /\ AllowGoPrivate
    /\ ~isPrivate[ch]
    /\ isPrivate' = [isPrivate EXCEPT ![ch] = TRUE]
    /\ act' = [kind |-> "go_private", event |-> None, reader |-> None, path |-> "none"]
    /\ UNCHANGED <<stored, coord, bind, member, evicted, liveSubs, liveSnapshot, stampAudience>>

\* Repo binding points to a deleted/missing channel (fail closed).
BindMissing(r) ==
    /\ AllowBindMiss
    /\ bind[r] \in Channels
    /\ bind' = [bind EXCEPT ![r] = Missing]
    /\ act' = [kind |-> "bind_missing", event |-> None, reader |-> None, path |-> "none"]
    /\ UNCHANGED <<stored, coord, isPrivate, member, evicted, liveSubs, liveSnapshot, stampAudience>>

\* Reader opens a global WebSocket subscription (receives NIP-34, discussion, ordinary notes).
SubscribeLive(u) ==
    /\ "live" \in AllowPaths
    /\ u \notin liveSubs
    /\ liveSubs' = liveSubs \cup {u}
    /\ liveSnapshot' = IF "skip-evict-on-live" \in Faults
                       THEN [liveSnapshot EXCEPT ![u] =
                               {ch \in Channels : ~isPrivate[ch] \/ (u \in member[ch] /\ ch \in CredScope[u])}]
                       ELSE liveSnapshot
    /\ act' = [kind |-> "subscribe", event |-> None, reader |-> u, path |-> "live"]
    /\ UNCHANGED <<stored, coord, bind, isPrivate, member, evicted, stampAudience>>

\* Reader is removed from channel ch. Global live subscriptions stay open,
\* so fanout must enforce revocation on every subsequent repo/discussion event.
Evict(u, ch) ==
    /\ AllowEvict
    /\ u \in member[ch]
    /\ member' = [member EXCEPT ![ch] = member[ch] \ {u}]
    /\ evicted' = evicted \cup {<<u, ch>>}
    /\ act' = [kind |-> "evict", event |-> None, reader |-> u, path |-> "none"]
    /\ UNCHANGED <<stored, coord, bind, isPrivate, liveSubs, liveSnapshot, stampAudience>>

\* Explicit re-admission clears prior eviction for <<u, ch>>.
Admit(u, ch) ==
    /\ AllowAdmit
    /\ <<u, ch>> \in evicted
    /\ member' = [member EXCEPT ![ch] = member[ch] \cup {u}]
    /\ evicted' = evicted \ {<<u, ch>>}
    /\ act' = [kind |-> "admit", event |-> None, reader |-> u, path |-> "none"]
    /\ UNCHANGED <<stored, coord, bind, isPrivate, liveSubs, liveSnapshot, stampAudience>>

\* Delivery / query / search / COUNT evaluation that delivers e to u on path.
Deliver(e, u, path) ==
    /\ path \in AllowPaths
    /\ e \in stored
    /\ (path = "live" => u \in liveSubs)
    /\ AllowDeliver(e, u, path, EffectiveCoord(e))
    /\ act' = [kind |-> "deliver", event |-> e, reader |-> u, path |-> path]
    /\ UNCHANGED <<stored, coord, bind, isPrivate, member, evicted, liveSubs,
                   liveSnapshot, stampAudience>>

Next ==
    \/ \E e \in Events : Ingest(e)
    \/ \E e \in Events : LegacyWrite(e)
    \/ \E ch \in Channels : GoPrivate(ch)
    \/ \E r \in Repos : BindMissing(r)
    \/ \E u \in Readers : SubscribeLive(u)
    \/ \E u \in Readers, ch \in Channels : Evict(u, ch)
    \/ \E u \in Readers, ch \in Channels : Admit(u, ch)
    \/ \E e \in Events, u \in Readers, p \in AllowPaths : Deliver(e, u, p)

Spec == Init /\ [][Next]_vars

\* ---------------------------------------------------------------------------
\* Type invariant and the five promises (stated without the evaluator)
\* ---------------------------------------------------------------------------

TypeOK ==
    /\ stored \subseteq Events
    /\ coord \in [Events -> CoordValues]
    /\ bind \in [Repos -> Channels \cup {None, Missing}]
    /\ isPrivate \in [Channels -> BOOLEAN]
    /\ member \in [Channels -> SUBSET Readers]
    /\ evicted \subseteq Readers \X Channels
    /\ liveSubs \subseteq Readers

\* 1. An unresolved event is never delivered on any path.
NeverDeliversUnresolved ==
    [][act'.kind = "deliver" => TrueCoord(act'.event) # Unresolved]_vars

\* 2. A resolved event reaches a reader only if that reader is in the repo's
\*    current audience at delivery time (ignoring Git grants).  Calls
\*    SpecAudience directly, never the relay evaluator's InAudience.
DeliversOnlyToAudience ==
    [][(act'.kind = "deliver" /\ IsResolved(TrueCoord(act'.event)))
        => SpecAudience(act'.reader, RepoOf(TrueCoord(act'.event)))]_vars

\* 3. Once a reader is evicted from a private channel (and not re-admitted),
\*    it receives nothing more bound to that channel, NIP-34 or discussion.
\*    Note: structurally a corollary of DeliversOnlyToAudience (because an
\*    evicted reader is absent from member[ch]), named separately so trace
\*    replay and fault checks isolate live-eviction bugs directly.
NothingAfterEvict ==
    [][(act'.kind = "deliver"
        /\ IsResolved(TrueCoord(act'.event))
        /\ bind[RepoOf(TrueCoord(act'.event))] \in Channels
        /\ isPrivate[bind[RepoOf(TrueCoord(act'.event))]])
        => <<act'.reader, bind[RepoOf(TrueCoord(act'.event))]>> \notin evicted]_vars

\* 4. A Git-only grantee (not a member of the repo's private channel) never
\*    receives discussion or NIP-34 events for that repo.
\*    Note: structurally a corollary of DeliversOnlyToAudience (because
\*    SpecAudience ignores GitGrant), named separately so trace replay and
\*    fault checks isolate Git-grant-to-discussion leaks directly.
GitGrantGivesNoAudience ==
    [][(act'.kind = "deliver"
        /\ IsResolved(TrueCoord(act'.event))
        /\ bind[RepoOf(TrueCoord(act'.event))] \in Channels
        /\ isPrivate[bind[RepoOf(TrueCoord(act'.event))]]
        /\ <<act'.reader, RepoOf(TrueCoord(act'.event))>> \in GitGrant)
        => act'.reader \in member[bind[RepoOf(TrueCoord(act'.event))]]]_vars

\* 5. A reply that arrives before its root stays unresolved until the root is
\*    stored, and once resolved it resolves to the root's repo (never a forged
\*    self-asserted `a` tag).
ReplyWaitsForRoot ==
    \A e \in stored :
        (EventKind[e] = "reply" /\ Parent[e] # None) =>
            /\ (Parent[e] \notin stored => coord[e] = Unresolved)
            /\ (Parent[e] \in stored /\ coord[e] # Unresolved
                    => coord[e] = TrueCoord(Parent[e]))

\* Reachability check (must be violated by the design as specified): proves
\* that a reply can genuinely resolve and be delivered to an authorized reader.
NeverDelivers ==
    [][act'.kind = "deliver" => EventKind[act'.event] # "reply"]_vars

\* Positive-control reachability (must be violated by the design as specified):
\* proves a resolved event for an unbound repository (bind[r] = None) is
\* delivered, contrasting with bind[r] = Missing which fails closed.
NeverDeliversUnbound ==
    [][(act'.kind = "deliver" /\ IsResolved(TrueCoord(act'.event)))
        => bind[RepoOf(TrueCoord(act'.event))] # None]_vars

=============================================================================

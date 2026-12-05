---------------------------- MODULE LiveKitHuddle ----------------------------
(***************************************************************************)
(* Huddle media authority: client <-> Buzz relay <-> LiveKit.              *)
(*                                                                         *)
(* The relay is not a media proxy.  It decides, mints a short LiveKit JWT  *)
(* bound to one exact room, and later evicts.  The client takes the token  *)
(* straight to LiveKit.  LiveKit presence is a cache of Buzz authority:    *)
(* the relay keeps no seat table, and a sweep re-derives every seat's      *)
(* validity from Buzz state (docs/livekit-huddles.md).                     *)
(*                                                                         *)
(* WHAT IS CHECKED                                                         *)
(*                                                                         *)
(*   Safety (invariants):                                                  *)
(*     MintAuthorized        the relay mints only for a key that holds     *)
(*                           authority in the room's own community.        *)
(*     CommunitySeparation   participants who share a room were admitted   *)
(*                           in the same community.                        *)
(*     SidePublishOwnerOnly  in an agent's side room only the agent's      *)
(*                           owner can publish, so the agent hears only    *)
(*                           its owner.                                    *)
(*     AgentDeafInMain       an agent never subscribes in a main room.     *)
(*   Liveness:                                                             *)
(*     Eviction              once a key loses authority in a community,    *)
(*                           eventually it holds no seat there, and no     *)
(*                           side room of its admissions has anyone, for   *)
(*                           good.                                         *)
(*     Retirement            once an admission's deadline has passed and   *)
(*                           no renew of it is in flight, it and its side  *)
(*                           room eventually hold no seat, for good.  An   *)
(*                           explicit leave removes at once, but           *)
(*                           a join already past LiveKit's check outlives  *)
(*                           it, so the deadline is what retires an        *)
(*                           admission (leave, lost join reply, crash).    *)
(*                                                                         *)
(*   "A revoked seat never rejoins" is NOT a property of this design, and  *)
(*   cannot be one on LiveKit: a join that passed LiveKit's revocation     *)
(*   check before the tombstone was written registers afterwards, and the  *)
(*   server then hands it a refreshed token issued after the cutoff.  The  *)
(*   coverage check NeverRejoinAfterRemove must be violated to show the    *)
(*   model reaches that race; Eviction shows the sweep closes it.          *)
(*                                                                         *)
(* HOW IT IS CHECKED                                                       *)
(*                                                                         *)
(*   docs/spec/check.sh livekit-* runs TLC.  The design as specified must  *)
(*   pass.  Each element of Faults is a seeded design error and must       *)
(*   violate the property check.sh names for it.                           *)
(*                                                                         *)
(* MODELING DECISIONS                                                      *)
(*                                                                         *)
(*   - One huddle id exists in every community, the worst case for         *)
(*     separation: only the community distinguishes the two huddles.      *)
(*   - auth[k] is the set of communities where key k may be in the huddle *)
(*     now.  It folds membership, role, ban, archive, NIP-FI assertion and *)
(*     agent-owner link: each only ever removes authority here.  Regaining *)
(*     authority is a fresh admission, so it is left out.  An admission's  *)
(*     own deadline is separate (gone): only its client renews it.         *)
(*   - The sweep reads the community from the room name alone, never from  *)
(*     the request or webhook that triggered it.                           *)
(*   - Every token ever issued, by the relay or by LiveKit's refresh, may  *)
(*     be presented any number of times: bearer tokens leak.  A seat (an   *)
(*     identity in a room) holds its best token: fresh, stale or none.     *)
(*   - LiveKit's join is two steps, as in the server (pkg/service/         *)
(*     auth.go:114-125 then rtcservice.go:402-410): the revocation check,  *)
(*     then registration.  Anything may happen in between.                 *)
(*   - No clock.  RemoveParticipant with revoke_token_ts = now + 30 s      *)
(*     rejects every token of that identity and room issued before then    *)
(*     (roomservice.go:256-262 adds the leeway that auth.go:154 takes      *)
(*     away), so a removal makes the seat's tokens stale.  A token LiveKit *)
(*     refreshes later is fresh, which is the worst case for the 30 s.     *)
(*   - Timing.  LiveKit refreshes a participant's token on join and every *)
(*     5 min (roommanager.go:63, 779-790), and whenever its attributes     *)
(*     change (participant.go:859-890, roommanager.go:627-632), which is   *)
(*     what renew does.  Renewal is modeled on its own below; this         *)
(*     paragraph is about the other two.  A refreshed token beats a        *)
(*     removal only if issued 30 s or more after it.  So a removed seat   *)
(*     cannot come back if                                                 *)
(*       T1  the relay removes an invalid participant within its sweep     *)
(*           period, which is well under 5 min, and                        *)
(*       T2  a join registers within 30 s of passing LiveKit's check (the  *)
(*           server gives up after 3 attempts of 3-5 s, rtcservice.go:408).*)
(*     Under T1 and T2 the only refresh that is not stale is one for a     *)
(*     participant the sweep would keep.                                   *)
(*   - Webhooks and the periodic tick both just run the sweep for one      *)
(*     participant, so they are one action.  A forged or replayed webhook  *)
(*     is harmless because it only triggers a check against Buzz state.    *)
(*   - Renewal.  The relay decides a renew while the participant is valid, *)
(*     then sets its attributes, and LiveKit refreshes the token at once.  *)
(*     That last step may land arbitrarily late: after a loss of authority,*)
(*     a removal or a deadline, so it is unguarded, and it may bring back  *)
(*     a deadline that has passed: LiveKit has no compare-and-set, so      *)
(*     nothing fences the write.  That is the client's own renewal, asked  *)
(*     for in time.  The relay decides a renew only for a valid admission, *)
(*     so after a loss of authority, or a deadline with nothing in flight, *)
(*     no new one starts and only finitely many are still in flight.  The  *)
(*     deadline written is absolute, decision time + lease, so a late      *)
(*     write cannot extend an admission past its last renew decision plus  *)
(*     one lease.                                                          *)
(*   - RemoveParticipant removes, then writes the tombstone, and the write *)
(*     can fail (roomservice.go:265-273).  The participant is gone either  *)
(*     way, so presence is no retry ledger; the next use of a surviving    *)
(*     token is.  Strong fairness: the revocation store is not down for    *)
(*     ever.                                                               *)
(***************************************************************************)
EXTENDS Naturals

CONSTANTS
    Humans, Agents,     \* keys
    Owner,              \* Owner[g]: the human who owns agent g
    Communities,
    InitAuth,           \* InitAuth[k]: communities where key k starts authorized
    Main, None, NoAdm,  \* model values: the main room, a room name without a
                        \* community, no admission
    MaxRestarts,        \* bound on LiveKit restarts
    Leaves,             \* model leaves, deadlines and renewals
    History,            \* record removals, for the coverage check
    SnapshotStartsMissing, \* focused sweep model starts before the owner registers
    Faults              \* seeded design errors; {} for the design as specified

Keys == Humans \cup Agents
FaultNames ==
    {"sweep-stale-main-seat", "sweep-remove-fresh-main",
     "client-community", "room-no-community",
     "side-unscoped", "side-any-member",
     "agent-publishes-side", "agent-hears-main", "empty-room", "no-revocation",
     "single-remove", "sweep-main-only", "webhook-authority", "no-deadline",
     "side-agent-unbound", "renew-unchecked", "sweep-no-main-reread",
     "sweep-no-side-reread", "sweep-parallel-rereads", "timeout-publishes",
     "renew-restores", "skip-timeout-reconcile"}

ASSUME Owner \in [Agents -> Humans]
ASSUME InitAuth \in [Keys -> SUBSET Communities]
ASSUME Leaves \in BOOLEAN /\ History \in BOOLEAN /\ Faults \subseteq FaultNames
ASSUME SnapshotStartsMissing \in BOOLEAN
Fault(f) == f \in Faults

VARIABLES
    auth,      \* Buzz state: [Keys -> SUBSET Communities]
    adms,      \* adms[<<k, hc>>]: the community of key k's admission on host
               \* hc, or NoAdm.  The relay stores none of this: it is what
               \* the identity and the room name encode.  One admission per
               \* key and host suffices; a second device repeats the checks.
    tok,       \* tok[s]: the best token seat s holds: "fresh", "stale", "none"
    roomless,  \* admissions holding a token that names no room
    pending,   \* seats whose join passed LiveKit's check, not yet registered
    present,   \* LiveKit participants
    tomb,      \* seats in LiveKit's revocation store
    restarts,  \* LiveKit restarts so far
    gone,      \* admissions whose deadline has passed
    renewing,  \* admissions with a renew decided but not yet applied
    removed,   \* history: seats the relay has removed
    unauth,    \* history: the relay minted without authority
    snapshot   \* focused sweep and permission specs only
vars == <<auth, adms, tok, roomless, pending, present, tomb, restarts, gone, renewing, removed, unauth>>

Adm == Keys \X Communities
Live == {i \in Adm : adms[i] # NoAdm}
Key(i) == i[1]
Com(i) == adms[i]
Agent(i) == Key(i) \in Agents

\* A room name: the huddle's main room (side = Main), or the side room of
\* agent admission side.
Rooms == [c : Communities \cup {None}, side : {Main} \cup (Agents \X Communities)]
RoomName(c, side) == [c |-> IF Fault("room-no-community") THEN None ELSE c, side |-> side]
Seats == [adm : Adm, room : Rooms]
Seat(i, r) == [adm |-> i, room |-> r]
LiveRooms == {RoomName(c, a) : c \in Communities, a \in {Main} \cup (Live \cap (Agents \X Communities))}

-----------------------------------------------------------------------------
\* The relay's decision (crates/buzz-huddle-gate).  LiveKit enforces the
\* grants a token carries; they are a function of the admission and room.

\* canPublish (microphone) and canSubscribe for admission i in room r.
Pub(i, r) == IF r.side = Main THEN TRUE ELSE ~Agent(i) \/ Fault("agent-publishes-side")
Sub(i, r) == IF r.side = Main THEN ~Agent(i) \/ Fault("agent-hears-main") ELSE Agent(i)

\* May the holder of main admission m get a seat in agent admission a's
\* side room?  The agent itself, or its owner, in the same community.
SideOk(m, a) ==
    /\ Agent(a)
    /\ Com(m) = Com(a) \/ Fault("side-unscoped")
    /\ \/ m = a
       \/ Key(m) = Owner[Key(a)]
       \/ Fault("side-any-member") /\ ~Agent(m)
    /\ Com(m) \in auth[Key(m)]
    /\ Com(a) \in auth[Key(a)]
    /\ m \notin gone /\ a \notin gone

\* The sweep's verdict for a LiveKit participant, from Buzz state and the
\* participant's identity, room name and relay-set attributes alone.
ValidIn(p, g) ==
    \/ LET c == p.room.c IN
       /\ c \in auth[Key(p.adm)]
       /\ p.adm \notin g \/ Fault("no-deadline")
       \* A side room's name embeds its main room and the agent's identity,
       \* so the sweep binds both exact admissions: the seat's identity
       \* must be the one admitted in that main room (so its community is
       \* c), and another admission of the same key cannot stand in for a.
       /\ p.room.side # Main =>
            LET a == p.room.side IN
            /\ Com(p.adm) = c
            /\ c \in auth[Key(a)]
            /\ a \notin g \/ Fault("side-agent-unbound")
            /\ p.adm = a \/ Key(p.adm) = Owner[Key(a)]
    \* The relay trusts LiveKit's report that a participant joined.
    \/ Fault("webhook-authority")

Valid(p) == ValidIn(p, gone)

-----------------------------------------------------------------------------
\* LiveKit's revocation check (pkg/service/auth.go:114-125, 144-155).  A
\* token with no room skips it.  Under the empty-room fault it then joins
\* any room, the worst case: today the server refuses it later (utils.go:387),
\* which is the only fence, so the relay never mints one.
Holds(s) == s.adm \in roomless \/ tok[s] = "fresh" \/ (tok[s] = "stale" /\ s \notin tomb)

Init ==
    /\ auth = InitAuth
    /\ adms = [i \in Adm |-> NoAdm]
    /\ tok = [s \in Seats |-> "none"]
    /\ roomless = {}
    /\ pending = {}
    /\ present = {}
    /\ tomb = {}
    /\ restarts = 0
    /\ gone = {}
    /\ renewing = {}
    /\ removed = {}
    /\ unauth = FALSE

Mint(i, r, ok) ==
    /\ IF Fault("empty-room")
       THEN roomless' = roomless \cup {i} /\ UNCHANGED tok
       ELSE tok' = [tok EXCEPT ![Seat(i, r)] = "fresh"] /\ UNCHANGED roomless
    /\ unauth' = (unauth \/ ~ok)

\* Key k asks the relay on host community hc for a main-room seat.  The
\* community comes from the request host, never from the client: under the
\* fault, a client-claimed community cc is used instead.
MintMain(k, hc, cc) ==
    LET c == IF Fault("client-community") THEN cc ELSE hc
        i == <<k, hc>>
    IN /\ adms[i] = NoAdm
       /\ hc \in auth[k]
       /\ adms' = [adms EXCEPT ![i] = c]
       /\ Mint(i, RoomName(c, Main), c \in auth[k])
       /\ UNCHANGED <<auth, pending, present, tomb, restarts, gone, renewing, removed>>

\* The holder of main admission m asks for its seat in agent admission a's
\* side room, which is named in a's community.  Asking again re-mints.
MintSide(m, a) ==
    /\ SideOk(m, a)
    /\ Mint(m, RoomName(Com(a), a), Com(a) \in auth[Key(m)] /\ m \notin gone /\ a \notin gone)
    /\ UNCHANGED <<auth, adms, pending, present, tomb, restarts, gone, renewing, removed>>

\* LiveKit step 1: a holder presents a token for seat s.  The seat may be
\* present already: a second join of one identity replaces the first, as a
\* reconnecting client's does.
Pass(s) ==
    /\ s \notin pending
    /\ Holds(s)
    /\ pending' = pending \cup {s}
    /\ UNCHANGED <<auth, adms, tok, roomless, present, tomb, restarts, gone, renewing, removed, unauth>>

\* LiveKit step 2: the join registers (rtcservice.go:402-410).  Anything may
\* happen between the two steps.
Register(p) ==
    /\ pending' = pending \ {p}
    /\ present' = present \cup {p}
    /\ UNCHANGED <<auth, adms, tok, roomless, tomb, restarts, gone, renewing, removed, unauth>>

\* LiveKit refreshes a participant's token, issued now (roommanager.go:779,
\* 789, 1175; protocol auth/accesstoken.go:221-222 sets nbf to now).  Only
\* a valid participant gets a fresh one, by timing assumptions T1 and T2
\* (see MODELING DECISIONS): every other refresh lands inside the window
\* revoke_token_ts covers and is stale, which changes nothing here.
Refresh(p) ==
    /\ Valid(p)
    /\ tok[p] # "fresh"
    /\ tok' = [tok EXCEPT ![p] = "fresh"]
    /\ UNCHANGED <<auth, adms, roomless, pending, present, tomb, restarts, gone, renewing, removed, unauth>>

\* RemoveParticipant with revoke_token_ts (roomservice.go:238-277): the
\* participant goes, and if the tombstone is stored every token the seat
\* holds is stale.
Remove(p, stored) ==
    /\ present' = present \ {p}
    /\ IF Fault("no-revocation") \/ ~stored THEN UNCHANGED <<tok, tomb>>
       ELSE /\ tomb' = tomb \cup {p}
            /\ tok' = [tok EXCEPT ![p] = IF @ = "none" THEN "none" ELSE "stale"]
    /\ removed' = IF History \/ Fault("single-remove") THEN removed \cup {p} ELSE removed

\* The relay sweeps one participant: on a tick, a verified webhook, or a
\* ban or NIP-FI disconnect.
Sweep(p, stored) ==
    /\ p \in present
    /\ ~Valid(p)
    /\ Fault("sweep-main-only") => p.room.side = Main
    /\ Fault("single-remove") => p \notin removed
    /\ Remove(p, stored)
    /\ UNCHANGED <<auth, adms, roomless, pending, restarts, gone, renewing, unauth>>

\* An explicit leave removes every seat of admission i and of its side
\* room.  It changes no Buzz fact, so a join of i already past LiveKit's
\* check registers afterwards and the sweep keeps it until i's deadline.
Leave(i) ==
    \E p \in present :
        /\ p.adm = i \/ p.room.side = i
        /\ Remove(p, TRUE)
        /\ UNCHANGED <<auth, adms, roomless, pending, restarts, gone, renewing, unauth>>

\* Every seat whose deadline depends on admission i: its own, and every
\* seat in its side room (the owner's, when i is an agent).
Dependent(i) == {p \in present : p.adm = i \/ p.room.side = i}

\* The client of admission i asks to renew, and the relay decides it
\* (crates/buzz-huddle-gate) while the admission is valid.
DecideRenew(i) ==
    /\ (Com(i) \in auth[Key(i)] /\ i \notin gone) \/ Fault("renew-unchecked")
    /\ i \notin renewing
    /\ renewing' = renewing \cup {i}
    /\ UNCHANGED <<auth, adms, tok, roomless, pending, present, tomb, restarts, gone, removed, unauth>>

\* The relay sets buzz.deadline on every dependent seat it found valid,
\* and LiveKit refreshes each one's token on the change.  This may land
\* after the old deadline and bring it back (Meli's interleaving: deadline
\* 120, renew decided at 119, applied at 121).  UpdateParticipant fails for
\* an absent participant (roomservice.go:335-341), so only present seats
\* refresh.  livekit::renew skips a dependent that fails main_seat or
\* side_decision at decision; one that turns invalid before the update gets a
\* stale token by T1 and T2, as in Refresh.  So only seats valid once the
\* deadline moves refresh.
ApplyRenew(i) ==
    /\ renewing' = renewing \ {i}
    /\ gone' = gone \ {i}
    /\ tok' = [s \in Seats |->
         IF s \in Dependent(i) /\ (ValidIn(s, gone') \/ Fault("renew-unchecked")) THEN "fresh" ELSE tok[s]]
    /\ UNCHANGED <<auth, adms, roomless, pending, present, tomb, restarts, removed, unauth>>
\* The relay drops a decided renew: the recheck, the commit or the
\* old-deadline check before the update refuses it (livekit/http.rs).
AbandonRenew(i) ==
    /\ renewing' = renewing \ {i}
    /\ UNCHANGED <<auth, adms, tok, roomless, pending, present, tomb, restarts, gone, removed, unauth>>

\* Admission i's deadline passes: its client left, lost the join reply,
\* or stopped renewing.
Expire(i) ==
    /\ gone' = gone \cup {i}
    /\ UNCHANGED <<auth, adms, tok, roomless, pending, present, tomb, restarts, renewing, removed, unauth>>

\* Buzz state changes: a ban, a role or membership change, an archive, a
\* NIP-FI deny, or an owner unlinking an agent.  Regaining
\* authority is a fresh admission, so it is left out.
LoseAuthority(k, c) ==
    /\ c \in auth[k]
    /\ auth' = [auth EXCEPT ![k] = @ \ {c}]
    /\ UNCHANGED <<adms, tok, roomless, pending, present, tomb, restarts, gone, renewing, removed, unauth>>

\* A single-node LiveKit restart drops every participant and, with the
\* in-memory store, every revocation.
Restart ==
    /\ restarts < MaxRestarts
    /\ restarts' = restarts + 1
    /\ present' = {} /\ pending' = {} /\ tomb' = {}
    /\ UNCHANGED <<auth, adms, tok, roomless, gone, renewing, removed, unauth>>


Next ==
    \/ \E k \in Keys, hc \in Communities :
         \E cc \in IF Fault("client-community") THEN Communities ELSE {hc} :
           MintMain(k, hc, cc)
    \/ \E m, a \in Live : MintSide(m, a)
    \/ \E i \in Live, r \in LiveRooms : Pass(Seat(i, r))
    \/ \E p \in pending : Register(p)
    \/ \E p \in present : Refresh(p)
    \/ \E p \in present, stored \in BOOLEAN : Sweep(p, stored)
    \/ \E i \in Live : Leaves /\ (Leave(i) \/ (i \notin gone /\ Expire(i)))
    \/ \E i \in Live : Leaves /\ DecideRenew(i)
    \/ \E i \in renewing : ApplyRenew(i) \/ AbandonRenew(i)
    \/ \E k \in Keys, c \in Communities : LoseAuthority(k, c)
    \/ Restart

\* The seats the relay mints when no fault is seeded: in the admission's own
\* community, and a side room in its agent's community.  TypeOK checks that
\* no other seat is ever present then.
Minted == {s \in Seats : s.room.c = s.adm[2] /\ (s.room.side # Main => s.room.side[2] = s.room.c)}

\* Strong fairness per seat: the revocation store is not down for ever for
\* any one seat.  Fairness over "some seat" is too weak: an agent that keeps
\* renewing late is swept again and again, and that alone would satisfy it
\* while a retired seat's tombstone never lands.  Fairness for fewer seats
\* only admits more behaviours, so leaving out seats that never exist is
\* sound, and it keeps TLC's temporal check small.  Sweep must require
\* p \in present itself: fairness reads ENABLED of the action alone, and
\* a sweep of an absent seat, a step Next never takes, would rule out real
\* behaviours (it hid the single-remove counterexample).
Spec ==
    /\ Init /\ snapshot = None
    /\ [][Next /\ UNCHANGED snapshot]_<<vars, snapshot>>
    /\ \A p \in Minted : SF_vars(Sweep(p, TRUE))

-----------------------------------------------------------------------------
\* Properties

TypeOK ==
    /\ pending \subseteq [adm : Live, room : Rooms]
    /\ present \subseteq [adm : Live, room : Rooms]
    /\ tok \in [Seats -> {"fresh", "stale", "none"}]
    /\ gone \subseteq Live
    /\ renewing \subseteq Live
    /\ Faults \cap {"client-community", "side-unscoped", "room-no-community", "empty-room"} = {}
         => present \cup pending \subseteq Minted

\* The relay never mints for a key without authority where the room is.
MintAuthorized == ~unauth

\* Two participants share a room only if admitted in the same community.
CommunitySeparation == \A p, q \in present : p.room = q.room => Com(p.adm) = Com(q.adm)

\* In a side room only the agent's owner publishes: the agent hears its
\* owner and no one else.
SidePublishOwnerOnly ==
    \A p \in present : p.room.side # Main /\ Pub(p.adm, p.room) =>
        Key(p.adm) = Owner[Key(p.room.side)]

\* An agent never subscribes in a main room.
AgentDeafInMain == \A p \in present : Agent(p.adm) /\ p.room.side = Main => ~Sub(p.adm, p.room)

Safety == TypeOK /\ MintAuthorized /\ CommunitySeparation
          /\ SidePublishOwnerOnly /\ AgentDeafInMain

\* Once a key loses authority in a community, eventually it holds no seat
\* there and no side room of its admissions there has anyone, for good.
Gone(k, c) ==
    \A p \in present :
        /\ ~(Key(p.adm) = k /\ Com(p.adm) = c)
        /\ ~(p.room.side # Main /\ Key(p.room.side) = k /\ Com(p.room.side) = c)
Eviction == \A k \in Keys, c \in Communities : (c \notin auth[k]) ~> []Gone(k, c)

\* Once an admission's deadline has passed with no renew of it in flight,
\* eventually neither it nor its side room holds a seat, for good.  The
\* antecedent is stable: the relay decides no renew for a passed deadline.
Retired(i) == \A p \in present : p.adm # i /\ p.room.side # i
Retirement == \A i \in Adm : (i \in gone /\ i \notin renewing) ~> []Retired(i)

\* Coverage: must be violated.  A seat the relay removed is back.
NeverRejoinAfterRemove == \A p \in present : p \notin removed

\* Coverage: must be violated.  A renew decided in time is still in flight
\* after the deadline it extends has passed.
RenewBeforeDeadline == renewing \cap gone = {}

-----------------------------------------------------------------------------
\* Focused side sweep: one holder and its exact main dependency. The other
\* dependency stays valid; either one can exhibit this race. Values 1 and 2
\* stand for ordered deadlines. Zero means no participant. The authority
\* spec above checks the other policy rules. This spec isolates listing
\* order, renewal effects, and the gap between a decision and its RPC.

Unread == 3

SnapshotInit ==
    /\ Init
    /\ snapshot = [mainPresent |-> ~SnapshotStartsMissing,
                    mainLease |-> 1,
                    sideLease |-> IF SnapshotStartsMissing THEN 0 ELSE 1,
                    mainRead |-> Unread,
                    sideRead |-> Unread,
                    freshMain |-> Unread,
                    freshSide |-> Unread,
                    sideAtRecheck |-> 0,
                    now |-> 0,
                    decision |-> "pending",
                    staleMainDenial |-> FALSE,
                    staleExpiryDenial |-> FALSE,
                    removedValid |-> FALSE,
                    cutoffElapsed |-> FALSE,
                    rejoined |-> FALSE]

MainView == IF snapshot.mainPresent THEN snapshot.mainLease ELSE 0
ConsistentSeat(main, side) == side > snapshot.now /\ main >= side

ReadMain ==
    /\ snapshot.mainRead = Unread
    /\ snapshot' = [snapshot EXCEPT !.mainRead = MainView]

ReadSide ==
    /\ snapshot.sideRead = Unread
    /\ snapshot' = [snapshot EXCEPT !.sideRead = snapshot.sideLease]

\* Registration can follow the main listing. A holder that disconnects
\* from the main room can also register again before a removal takes effect.
RegisterMain ==
    /\ ~snapshot.mainPresent
    /\ snapshot' = [snapshot EXCEPT !.mainPresent = TRUE]

DisconnectMain ==
    /\ snapshot.mainPresent
    /\ snapshot' = [snapshot EXCEPT !.mainPresent = FALSE]

RegisterSide ==
    /\ MainView > snapshot.now /\ snapshot.sideLease = 0
    /\ snapshot.decision # "applied"
    /\ snapshot' = [snapshot EXCEPT !.sideLease = snapshot.mainLease]

DisconnectSide ==
    /\ snapshot.sideLease # 0
    /\ snapshot' = [snapshot EXCEPT !.sideLease = 0]

\* renew.rs writes main first. A side listing can see the dependent write
\* even though the pass already listed the old main participant.
RenewMain ==
    /\ MainView = 1 /\ snapshot.now = 0
    /\ snapshot' = [snapshot EXCEPT !.mainLease = 2]

RenewSide ==
    /\ snapshot.mainLease = 2 /\ snapshot.sideLease = 1
    /\ snapshot' = [snapshot EXCEPT !.sideLease = 2]

PassOldDeadline ==
    /\ snapshot.now = 0
    /\ snapshot' = [snapshot EXCEPT !.now = 1]

StartSideJudgment ==
    /\ snapshot.decision = "pending"
    /\ snapshot.mainRead # Unread
    /\ snapshot.sideRead \in {1, 2}
    /\ LET expired == snapshot.sideRead <= snapshot.now
           deny == ~ConsistentSeat(snapshot.mainRead, snapshot.sideRead)
           legacy == Fault("sweep-no-main-reread")
       IN snapshot' = [snapshot EXCEPT
                           !.decision = CASE ~deny -> "keep"
                                           [] legacy -> "remove"
                                           [] OTHER -> "recheck",
                           !.sideAtRecheck = snapshot.sideLease,
                           !.staleMainDenial =
                               legacy /\ ~expired /\ deny
                               /\ ConsistentSeat(MainView, snapshot.sideLease)]

ReadFreshSide ==
    /\ snapshot.decision = "recheck"
    /\ snapshot.freshSide = Unread
    /\ snapshot' = [snapshot EXCEPT
                        !.freshSide = IF Fault("sweep-no-side-reread")
                                      THEN snapshot.sideRead ELSE snapshot.sideLease]

ReadFreshMain ==
    /\ snapshot.decision = "recheck"
    /\ snapshot.freshMain = Unread
    /\ snapshot.freshSide # Unread \/ Fault("sweep-parallel-rereads")
    /\ snapshot' = [snapshot EXCEPT !.freshMain = MainView]

DecideSideRemoval ==
    /\ snapshot.decision = "recheck"
    /\ snapshot.freshMain # Unread
    /\ snapshot.freshSide # Unread
    /\ LET side == snapshot.freshSide
           expired == side <= snapshot.now
           deny == ~ConsistentSeat(snapshot.freshMain, side)
       IN snapshot' = [snapshot EXCEPT
                           !.decision = CASE side = 0 -> "gone"
                                           [] deny -> "remove"
                                           [] OTHER -> "keep",
                           !.staleExpiryDenial =
                               side # 0 /\ expired /\ snapshot.sideAtRecheck > snapshot.now]

ApplySideRemoval ==
    /\ snapshot.decision = "remove"
    /\ snapshot' = [snapshot EXCEPT
                        !.decision = "applied",
                        !.removedValid = ConsistentSeat(MainView, snapshot.sideLease),
                        !.sideLease = 0]

\* A cutoff bars a new token issued too early. Once the cutoff passes, the
\* client can mint a fresh token and rejoin if its main still has authority.
PassCutoff ==
    /\ snapshot.removedValid /\ ~snapshot.cutoffElapsed
    /\ snapshot' = [snapshot EXCEPT !.cutoffElapsed = TRUE]

RetrySide ==
    /\ snapshot.cutoffElapsed /\ ~snapshot.rejoined
    /\ MainView > snapshot.now
    /\ snapshot' = [snapshot EXCEPT
                        !.sideLease = snapshot.mainLease,
                        !.rejoined = TRUE]

SnapshotNext ==
    \/ ReadMain \/ ReadSide \/ RegisterMain \/ DisconnectMain \/ RegisterSide
    \/ DisconnectSide \/ RenewMain \/ RenewSide \/ PassOldDeadline
    \/ StartSideJudgment \/ ReadFreshSide \/ ReadFreshMain
    \/ DecideSideRemoval \/ ApplySideRemoval
    \/ PassCutoff \/ RetrySide

snapshotVars == <<vars, snapshot>>
SnapshotSpec == SnapshotInit /\ [][SnapshotNext /\ UNCHANGED vars]_snapshotVars

\* A confirmed denial never relies on an already stale main row from the
\* first pass, an inverted pair of re-read leases, or a side lease superseded
\* before revalidation started. A participant may still change after a read.
NoStaleMainDenial == ~snapshot.staleMainDenial
NoFreshRenewalInversion == ~(snapshot.freshMain = 1 /\ snapshot.freshSide = 2)
NoStaleSideExpiryDenial == ~snapshot.staleExpiryDenial
SnapshotSafety == NoStaleMainDenial /\ NoFreshRenewalInversion /\ NoStaleSideExpiryDenial

NoStaleMainRemoval == snapshot.decision = "applied" => NoStaleMainDenial
NoRenewalSkewRemoval == snapshot.mainRead = 1 /\ snapshot.sideRead = 2 => NoStaleMainRemoval
NoMissingMainRemoval == snapshot.mainRead = 0 => NoStaleMainRemoval

\* Coverage: an exact main dependency can register after the fresh read
\* and before the removal. RoomService has no conditional remove.
NoValidSeatRemoved == ~snapshot.removedValid
NoFreshRenewalSkewRemoval == NoFreshRenewalInversion \/ NoValidSeatRemoved
NoRemovalAfterMainRegisters == snapshot.freshMain = 0 => NoValidSeatRemoved


-----------------------------------------------------------------------------
\* Focused main sweep. The listing can expire while a renewal already decided
\* before the old deadline is applied. A RoomService error defers judgment.
\* Other authority is held fixed as in the side listing model.
MainSweepInit ==
    /\ Init
    /\ snapshot = [mainPresent |-> TRUE,
                    mainLease |-> 1,
                    mainRead |-> Unread,
                    now |-> 0,
                    renewalPending |-> FALSE,
                    decision |-> "pending",
                    validMainAtJudgment |-> FALSE,
                    removedValid |-> FALSE]

DecideMainRenewal ==
    /\ MainView = 1 /\ snapshot.now = 0
    /\ ~snapshot.renewalPending
    /\ snapshot' = [snapshot EXCEPT !.renewalPending = TRUE]

ApplyMainRenewal ==
    /\ snapshot.renewalPending /\ MainView = 1
    /\ snapshot' = [snapshot EXCEPT !.renewalPending = FALSE, !.mainLease = 2]

RejudgeMain ==
    /\ snapshot.decision = "pending"
    /\ snapshot.mainRead \in {1, 2}
    /\ snapshot.mainRead <= snapshot.now
    /\ LET legacy == Fault("sweep-stale-main-seat")
           observed == IF legacy THEN snapshot.mainRead ELSE MainView
       IN \/ ~legacy /\ snapshot' = [snapshot EXCEPT !.decision = "defer"]
          \/ snapshot' = [snapshot EXCEPT
                !.decision = CASE observed = 0 -> "gone"
                                [] observed > snapshot.now /\ ~Fault("sweep-remove-fresh-main") -> "keep"
                                [] OTHER -> "remove",
                !.validMainAtJudgment = MainView > snapshot.now]

ApplyMainRemoval ==
    /\ snapshot.decision = "remove"
    /\ snapshot' = [snapshot EXCEPT !.decision = "applied",
                    !.removedValid = MainView > snapshot.now,
                    !.mainPresent = FALSE]

MainSweepNext ==
    \/ ReadMain \/ DisconnectMain \/ RegisterMain \/ PassOldDeadline
    \/ DecideMainRenewal \/ ApplyMainRenewal \/ RejudgeMain \/ ApplyMainRemoval

MainSweepSpec == MainSweepInit /\ [][MainSweepNext /\ UNCHANGED vars]_snapshotVars

NoMainEvictionOfValidSeatAtJudgment ==
    snapshot.decision = "applied" => ~snapshot.validMainAtJudgment

\* A decided renewal can still land after a fresh judgment. RoomService
\* cannot make removal conditional on the observed deadline.
NoMainRenewalAfterRecheckRemoval == ~snapshot.removedValid

\* Conditional recovery: time passes, the client retries, and the main
\* dependency stays valid. RetrySide abstracts a new mint and registration.
SnapshotRecoverySpec ==
    /\ SnapshotSpec
    /\ WF_snapshotVars(PassCutoff /\ UNCHANGED vars)
    /\ WF_snapshotVars(RetrySide /\ UNCHANGED vars)
RecoversAfterCutoff ==
    (<>[](snapshot.removedValid /\ MainView > snapshot.now)) => <>snapshot.rejoined

-----------------------------------------------------------------------------
\* A valid seat can lose publishing authority without losing its admission.
\* This checks the permission at each successful decision. It abstracts the
\* read and permission update as one step. Renewal can narrow the microphone
\* grant, while sweep can restore it. This does not bound enforcement lag
\* or model admission from a token already past LiveKit's revocation check.
TimeoutSeats == {Seat(i, RoomName(i[2], Main)) : i \in Adm}
    \cup {Seat(a, RoomName(a[2], a)) : a \in Agents \X Communities}
    \cup {Seat(<<Owner[Key(a)], a[2]>>, RoomName(a[2], a)) :
            a \in Agents \X Communities}

Restricted(p, restrictions) ==
    \/ <<Key(p.adm), p.room.c>> \in restrictions
    \/ IF Agent(p.adm)
       THEN <<Owner[Key(p.adm)], p.room.c>> \in restrictions
       ELSE FALSE

TimeoutInit ==
    /\ Init
    /\ \E p \in TimeoutSeats :
       snapshot = [seat |-> p, restrictions |-> {}, observed |-> {},
                  operation |-> "none", priorPublish |-> FALSE,
                  publish |-> FALSE, subscribe |-> FALSE]

ChangeTimeout(k, c) ==
    LET entry == <<k, c>> IN
    snapshot' = [snapshot EXCEPT !.restrictions =
        IF entry \in @ THEN @ \ {entry} ELSE @ \cup {entry}]

DecideTimeout(operation) ==
    /\ ((operation = "mint") <=> (snapshot.operation = "none"))
    /\ LET p == snapshot.seat
       IN snapshot' = [snapshot EXCEPT
            !.observed = snapshot.restrictions,
            !.operation = operation,
            !.priorPublish = snapshot.publish,
            !.publish = Pub(p.adm, p.room)
                /\ (~Restricted(p, snapshot.restrictions) \/ Fault("timeout-publishes"))
                /\ (operation # "renew" \/ snapshot.publish \/ Fault("renew-restores")),
            !.subscribe = Sub(p.adm, p.room)]

TimeoutNext ==
    \/ \E k \in Keys, c \in Communities : ChangeTimeout(k, c)
    \/ \E op \in {"mint", "renew", "sweep"} : DecideTimeout(op)

TimeoutSpec == TimeoutInit /\ [][TimeoutNext /\ UNCHANGED vars]_snapshotVars

TimeoutGrantSafety ==
    LET p == snapshot.seat IN
    snapshot.operation # "none" =>
        /\ snapshot.publish = (Pub(p.adm, p.room) /\ ~Restricted(p, snapshot.observed)
                               /\ (snapshot.operation # "renew" \/ snapshot.priorPublish))
        /\ snapshot.subscribe = Sub(p.adm, p.room)

-----------------------------------------------------------------------------
\* A restore decided during a lift can land after a new timeout and a pass
\* that already saw the seat muted. Keep authority and the timeout stable
\* after reinstatement. A later successful pass corrects the permission.
LateRestoreInit ==
    /\ Init
    /\ snapshot = [stage |-> "lifted", publish |-> FALSE]

PlanRestore ==
    /\ snapshot.stage = "lifted"
    /\ snapshot' = [snapshot EXCEPT !.stage = "restore-planned"]

ObserveNewTimeout ==
    /\ snapshot.stage = "restore-planned"
    /\ ~snapshot.publish
    /\ snapshot' = [snapshot EXCEPT !.stage = "new-timeout-observed"]

ApplyLateRestore ==
    /\ snapshot.stage = "new-timeout-observed"
    /\ snapshot' = [snapshot EXCEPT !.stage = "restore-applied", !.publish = TRUE]

ReconcileTimeout ==
    /\ snapshot.stage = "restore-applied"
    /\ ~Fault("skip-timeout-reconcile")
    /\ snapshot' = [snapshot EXCEPT !.stage = "reconciled", !.publish = FALSE]

LateRestoreNext ==
    PlanRestore \/ ObserveNewTimeout \/ ApplyLateRestore \/ ReconcileTimeout

LateRestoreSpec ==
    /\ LateRestoreInit
    /\ [][LateRestoreNext /\ UNCHANGED vars]_snapshotVars
    /\ WF_snapshotVars(ReconcileTimeout /\ UNCHANGED vars)

NoLateRestore == ~snapshot.publish
ConvergesAfterRestore == (snapshot.stage = "restore-applied") ~> ~snapshot.publish
=============================================================================

---------------------- MODULE NipFiDisconnect ----------------------
\* Bounded scenario of NipFi.Remove/Regrant for one community grant.
\* Both pods start with sessions and queued work under generation 1.
\* The peer can miss notification entirely. Its eventual poll and a
\* delivered notification use the same disconnect_nip_fi match.
CONSTANT Fault
Pods == {"local", "peer"}
Routes == {"root", "audio"}
Signers == {"principal", "agent1", "agent2", "unrelated"}
Owner(k) == IF k \in {"agent1", "agent2"} THEN "principal" ELSE "none"
Sessions == [pod : Pods, route : Routes, issuer : {"home", "other", "jwt"},
             signer : Signers, generation : {1}]
Old == {s \in Sessions : s.issuer = "home" /\ s.signer # "unrelated"}
Fresh == {[s EXCEPT !.generation = 2] : s \in Old}

\* Match the removed generation at close time, even after regrant.
Matches(s) ==
    /\ s.issuer = "home" \/ Fault = "issuer"
    /\ s.signer = "principal" \/ (Fault # "owner" /\ Owner(s.signer) = "principal")
    /\ s.generation = 1 \/ Fault = "generation"
    /\ s.route # "audio" \/ Fault # "audio"
Close(sockets, pod) ==
    {s \in sockets : ~(s.pod = pod /\ Matches(s))}

VARIABLES grant, sockets, scanned
vars == <<grant, sockets, scanned>>
Init ==
    /\ grant = 1
    /\ sockets = Sessions
    /\ scanned = FALSE

Remove ==
    /\ grant = 1
    /\ grant' = 0
    /\ sockets' = Close(sockets, "local")
    /\ UNCHANGED scanned
Regrant ==
    /\ grant = 0
    /\ grant' = 2
    /\ sockets' = sockets \cup Fresh
    /\ UNCHANGED scanned
PeerScan ==
    /\ grant # 1 /\ ~scanned
    /\ scanned' = TRUE
    /\ sockets' = Close(sockets, "peer")
    /\ UNCHANGED grant
Spec == Init /\ [][Remove \/ Regrant \/ PeerScan]_vars

\* Check all decisions at each state, including before the peer scan.
\* Current is the shared grant read for the target issuer and principal.
\* New requests capture the grant. Live use and queued work compare it.
Current(s) == IF s.pod = "peer" /\ ~scanned /\ Fault = "cache" THEN 1 ELSE grant
CanUse(s) == Current(s) = s.generation \/ (Fault = "open" /\ s \in sockets)
CanRelease(s) == Current(s) = s.generation \/ (Fault = "schedule" /\ Current(s) # 0)
ImmediateRevocation ==
    /\ \A s \in Old : (Current(s) # 0) = (grant # 0)
    /\ \A s \in (Old \cap sockets) : CanUse(s) = (grant = 1)
    /\ \A s \in Old : CanRelease(s) = (grant = 1)
    /\ (grant = 2 => (\A s \in Fresh : CanUse(s) /\ CanRelease(s)))
ScopedDisconnect ==
    LET closed == {s \in Old : grant # 1 /\ (s.pod = "local" \/ scanned)}
    IN sockets = (Sessions \ closed) \cup (IF grant = 2 THEN Fresh ELSE {})
NoDelayedScan == ~(grant = 2 /\ ~scanned /\ Fresh \subseteq sockets)
=====================================================================

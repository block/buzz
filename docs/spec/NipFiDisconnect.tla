---------------------- MODULE NipFiDisconnect ----------------------
\* Bounded scenario of NipFi.Remove/Regrant for one community grant, or
\* of switching the whole list off and on again (scope "issuer").
\* Both pods start with sessions and queued work under the current grants:
\* generation 2 for the principal and its agents, 1 for another listed key.
\* The peer can miss notification entirely. Its eventual poll and a
\* delivered notification use the same disconnect_nip_fi match.
EXTENDS Naturals
CONSTANT Fault
Pods == {"local", "peer"}
Routes == {"root", "audio"}
Signers == {"principal", "agent1", "agent2", "unrelated"}
Owner(k) == IF k \in {"agent1", "agent2"} THEN "principal" ELSE "none"
Base(k) == IF k = "unrelated" THEN 1 ELSE 2
Sessions == {s \in [pod : Pods, route : Routes, issuer : {"home", "other", "jwt"},
                    signer : Signers, generation : {1, 2}] :
             s.generation = Base(s.signer)}
Listed == {s \in Sessions : s.issuer = "home"}
VARIABLES grant, sockets, scanned, scope
vars == <<grant, sockets, scanned, scope>>
\* A removal retires one principal; a switch-off retires every listed key.
Old == IF scope = "issuer" THEN Listed
       ELSE {s \in Listed : s.signer # "unrelated"}
Fresh == {[s EXCEPT !.generation = 3] : s \in Old}

\* Match the removed generation at close time, even after regrant. A
\* switch-off sends one message closing generations up to the newest one
\* it retired; re-enabling allocates larger ones.
Through == IF Fault = "through" THEN 1 ELSE 2
Below(g) == IF Fault = "exact" THEN g = Through ELSE g <= Through
Matches(s) ==
    /\ s.issuer = "home" \/ Fault = "issuer"
    /\ \/ scope = "issuer"
       \/ s.signer = "principal"
       \/ Fault # "owner" /\ Owner(s.signer) = "principal"
    /\ \/ IF scope = "issuer" THEN Below(s.generation) ELSE s.generation = 2
       \/ Fault = "generation"
    /\ s.route # "audio" \/ Fault # "audio"
Close(open, pod) ==
    {s \in open : ~(s.pod = pod /\ Matches(s))}

Init ==
    /\ grant = 1
    /\ sockets = Sessions
    /\ scanned = FALSE
    /\ scope \in {"grant", "issuer"}

Remove ==
    /\ grant = 1
    /\ grant' = 0
    /\ sockets' = Close(sockets, "local")
    /\ UNCHANGED <<scanned, scope>>
Regrant ==
    /\ grant = 0
    /\ grant' = 2
    /\ sockets' = sockets \cup Fresh
    /\ UNCHANGED <<scanned, scope>>
PeerScan ==
    /\ grant # 1 /\ ~scanned
    /\ scanned' = TRUE
    /\ sockets' = Close(sockets, "peer")
    /\ UNCHANGED <<grant, scope>>
Spec == Init /\ [][Remove \/ Regrant \/ PeerScan]_vars

\* Check all decisions at each state, including before the peer scan.
\* Current is the shared grant read for the target issuer and principal.
\* New requests capture the grant. Live use and queued work compare it.
\* grant is 1 while the original grants stand, 0 once retired, 2 once
\* granted again under generation 3.
Read(s) == IF grant = 1 THEN s.generation ELSE IF grant = 0 THEN 0 ELSE 3
Current(s) == IF s.pod = "peer" /\ ~scanned /\ Fault = "cache"
              THEN s.generation ELSE Read(s)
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

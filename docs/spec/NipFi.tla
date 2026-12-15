--------------------------- MODULE NipFi ---------------------------
\* The host selects local. A second community has an independent list.
\* By symmetry, principal is the self signer or the owner of delegate.
\* Roles classify evidence only. Both admissions consult the same list.
\* HTTP and WS share admission. JWT is outside this model.
CONSTANT Fault
Roles == {"Client", "Agent"}
VARIABLES other, local, configured, role, evidence, access, stage, current, fresh, fenced, enqueueOK
context == <<other, local, configured, role, evidence, access>>
vars == <<context, stage, current, fresh, fenced, enqueueOK>>
Keys == {"principal", "delegate"}

Init ==
    /\ other \in SUBSET Keys
    /\ local \in SUBSET Keys
    /\ configured \in BOOLEAN
    /\ (configured \/ local = {})
    /\ role \in Roles
    \* Abstract signature, signer, lifetime and OA checks at admission.
    /\ evidence \in {"valid", "invalid", "foreign", "badOA"}
    /\ (evidence = "badOA" => role = "Agent")
    /\ access \in {"allowed", "nonmember", "banned", "noChannel"}
    /\ stage = "request"
    /\ current = local
    /\ fresh = TRUE
    /\ fenced = FALSE
    /\ enqueueOK = FALSE

Admit ==
    /\ stage = "request"
    /\ evidence # "invalid"
    /\ evidence # "foreign" \/ Fault = "audience"
    /\ evidence # "badOA" \/ Fault = "oa"
    /\ "principal" \in current
       \/ (Fault = "borrow" /\ "principal" \in other)
       \/ (Fault = "client" /\ role = "Client")
       \/ (Fault = "owner" /\ role = "Agent" /\ "delegate" \in current)
    /\ stage' = "live"
    /\ UNCHANGED <<context, current, fresh, fenced, enqueueOK>>

\* Policy may change before another pod uses the admission snapshot.
Pending == stage \in {"live", "queued"}
Remove ==
    /\ Pending /\ "principal" \in current
    /\ current' = current \ {"principal"}
    /\ fenced' = TRUE
    /\ UNCHANGED <<context, stage, fresh, enqueueOK>>

Regrant ==
    /\ Pending /\ fenced /\ "principal" \notin current
    /\ current' = current \cup {"principal"}
    /\ UNCHANGED <<context, stage, fresh, fenced, enqueueOK>>

\* Earliest live deadline, including the owner's OA bound for Agent.
Expire ==
    /\ Pending /\ fresh
    /\ fresh' = FALSE
    /\ UNCHANGED <<context, stage, current, fenced, enqueueOK>>

LoseAccess ==
    /\ stage = "queued" /\ access = "allowed"
    /\ access' \in {"nonmember", "banned", "noChannel"}
    /\ UNCHANGED <<other, local, configured, role, evidence, stage, current,
                   fresh, fenced, enqueueOK>>

\* Removal leaves the socket open throughout the trace (no notification).
\* A fence records that the captured generation no longer matches.
\* Snapshot the enqueue decision for the invariant. Live admission
\* expiry cannot undo it. Execution checks all durable gates atomically.
Trusted == "principal" \in current /\ ~fenced
Use ==
    /\ Pending
    /\ stage = "queued" \/ fresh \/ Fault = "expired"
    /\ stage' \in (IF stage = "live" THEN {"served", "queued"} ELSE {"executed"})
    /\ Trusted
       \/ (stage' = "served" /\ Fault = "cached")
       \/ (stage' = "served" /\ Fault = "live-regrant" /\ "principal" \in current)
       \/ (stage = "queued" /\ Fault = "snapshot")
       \/ (stage = "queued" /\ Fault = "regrant" /\ "principal" \in current)
    /\ access = "allowed" \/ Fault = "grant"
       \/ (stage = "queued" /\ Fault = "permissions")
    /\ enqueueOK' = IF stage' = "queued"
                    THEN fresh /\ Trusted /\ access = "allowed"
                    ELSE enqueueOK
    /\ UNCHANGED <<context, current, fresh, fenced>>

Spec == Init /\ [][Admit \/ Remove \/ Regrant \/ Expire \/ LoseAccess \/ Use]_vars

Accepted == stage # "request"
SelfTrusted == (Accepted /\ role = "Client") =>
    "principal" \in local /\ evidence # "invalid"
DelegationTrusted == (Accepted /\ role = "Agent") =>
    "principal" \in local /\ evidence \notin {"badOA", "invalid"}
CommunityBound == Accepted =>
    evidence # "foreign" /\ configured /\ "principal" \in local
MembershipIndependent == stage \in {"served", "executed"} => access = "allowed"
LiveTrustCurrent ==
    /\ (stage = "served" => Trusted /\ fresh)
    /\ (stage \in {"queued", "executed"} => enqueueOK)
DeferredTrustCurrent == stage = "executed" => Trusted

\* Expected counterexamples demonstrate reachability.
NoSelf == ~(stage = "served" /\ role = "Client")
NoAgent == ~(stage = "executed" /\ role = "Agent" /\ "delegate" \notin local)
NoExecutionAfterExpiry == ~(stage = "executed" /\ ~fresh)
NoRegrant == ~(stage = "queued" /\ fenced /\ "principal" \in current)
NoRemoval == ~(stage = "queued" /\ "principal" \notin current /\ fresh)
=====================================================================

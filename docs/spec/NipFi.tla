--------------------------- MODULE NipFi ---------------------------
\* One host-selected community. Role bits represent the relevant key
\* (client signer or OA owner). Empty scopes include default-off.
\* HTTP and WS share admission. JWT is outside this model.
CONSTANT Fault
Roles == {"Client", "Agent"}
VARIABLES relay, local, override, role, evidence, access, stage, current, fresh, fenced, enqueueOK
context == <<relay, local, override, role, evidence, access>>
vars == <<context, stage, current, fresh, fenced, enqueueOK>>
Effective == IF override THEN local ELSE relay

Init ==
    /\ relay \in SUBSET Roles
    /\ local \in SUBSET Roles
    /\ override \in BOOLEAN
    /\ role \in Roles
    \* Abstract signature, signer, lifetime and OA checks at admission.
    /\ evidence \in {"valid", "invalid", "foreign", "badOA"}
    /\ (evidence = "badOA" => role = "Agent")
    /\ access \in {"allowed", "nonmember", "banned", "noChannel"}
    /\ stage = "request"
    /\ current = Effective
    /\ fresh = TRUE
    /\ fenced = FALSE
    /\ enqueueOK = FALSE

Admit ==
    /\ stage = "request"
    /\ evidence # "invalid"
    /\ evidence # "foreign" \/ Fault = "audience"
    /\ evidence # "badOA" \/ Fault = "oa"
    /\ role \in current
       \/ (Fault = "merge" /\ role \in relay)
       \/ (Fault = "client" /\ role = "Client")
       \/ (Fault = "owner" /\ role = "Agent" /\ "Client" \in current)
    /\ stage' = "live"
    /\ UNCHANGED <<context, current, fresh, fenced, enqueueOK>>

\* Policy may change before another pod uses the admission snapshot.
Pending == stage \in {"live", "queued"}
Remove ==
    /\ Pending /\ role \in current
    /\ current' = current \ {role}
    /\ fenced' = TRUE
    /\ UNCHANGED <<context, stage, fresh, enqueueOK>>

Regrant ==
    /\ Pending /\ fenced /\ role \notin current
    /\ current' = current \cup {role}
    /\ UNCHANGED <<context, stage, fresh, fenced, enqueueOK>>

Expire ==
    /\ Pending /\ fresh
    /\ fresh' = FALSE
    /\ UNCHANGED <<context, stage, current, fenced, enqueueOK>>

LoseAccess ==
    /\ stage = "queued" /\ access = "allowed"
    /\ access' \in {"nonmember", "banned", "noChannel"}
    /\ UNCHANGED <<relay, local, override, role, evidence, stage, current,
                   fresh, fenced, enqueueOK>>

\* Snapshot the enqueue decision for the invariant. Ordinary assertion
\* expiry cannot undo it. Execution checks all durable gates atomically.
Trusted == role \in current /\ ~fenced
Use ==
    /\ Pending
    /\ stage = "queued" \/ fresh \/ Fault = "expired"
    /\ Trusted
       \/ (stage = "live" /\ Fault = "cached")
       \/ (stage = "queued" /\ Fault = "snapshot")
       \/ (stage = "queued" /\ Fault = "regrant" /\ role \in current)
    /\ access = "allowed" \/ Fault = "grant"
       \/ (stage = "queued" /\ Fault = "permissions")
    /\ stage' \in (IF stage = "live" THEN {"served", "queued"} ELSE {"executed"})
    /\ enqueueOK' = IF stage' = "queued"
                    THEN fresh /\ Trusted /\ access = "allowed"
                    ELSE enqueueOK
    /\ UNCHANGED <<context, current, fresh, fenced>>

Spec == Init /\ [][Admit \/ Remove \/ Regrant \/ Expire \/ LoseAccess \/ Use]_vars

Accepted == stage # "request"
SelfTrusted == (Accepted /\ role = "Client") =>
    "Client" \in Effective /\ evidence # "invalid"
DelegationTrusted == (Accepted /\ role = "Agent") =>
    "Agent" \in Effective /\ evidence \notin {"badOA", "invalid"}
CommunityBound == Accepted =>
    evidence # "foreign" /\ (override => role \in local)
MembershipIndependent == stage \in {"served", "executed"} => access = "allowed"
LiveTrustCurrent ==
    /\ (stage = "served" => Trusted /\ fresh)
    /\ (stage \in {"queued", "executed"} => enqueueOK)
DeferredTrustCurrent == stage = "executed" => Trusted

\* Expected counterexamples demonstrate reachability.
NoSelf == ~(stage = "served" /\ role = "Client" /\ ~override)
NoAgent == ~(stage = "executed" /\ role = "Agent" /\ override)
NoExecutionAfterExpiry == ~(stage = "executed" /\ ~fresh)
NoRegrant == ~(stage = "queued" /\ fenced /\ role \in current)
NoRemoval == ~(stage = "queued" /\ role \notin current /\ fresh)
=====================================================================

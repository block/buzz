--------------------------- MODULE NipFi ---------------------------
\* One host-selected community. Role bits represent the relevant key
\* (client signer or OA owner). Empty scopes include default-off.
\* HTTP and WS share admission. JWT is outside this model.
CONSTANT Fault
Roles == {"Client", "Agent"}
VARIABLES relay, local, override, role, evidence, access, stage, current, fresh
context == <<relay, local, override, role, evidence, access>>
vars == <<context, stage, current, fresh>>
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
    /\ UNCHANGED <<context, current, fresh>>

\* Policy may change before another pod uses the admission snapshot.
Pending == stage \in {"live", "queued"}
Remove ==
    /\ Pending /\ role \in current
    /\ current' = current \ {role}
    /\ UNCHANGED <<context, stage, fresh>>

Expire ==
    /\ Pending /\ fresh
    /\ fresh' = FALSE
    /\ UNCHANGED <<context, stage, current>>

Use ==
    /\ Pending
    /\ fresh \/ Fault = "expired"
    /\ role \in current
       \/ (stage = "live" /\ Fault = "cached")
       \/ (stage = "queued" /\ Fault = "snapshot")
    /\ access = "allowed" \/ Fault = "grant"
    /\ stage' \in (IF stage = "live" THEN {"served", "queued"} ELSE {"executed"})
    /\ UNCHANGED <<context, current, fresh>>

Spec == Init /\ [][Admit \/ Remove \/ Expire \/ Use]_vars

Accepted == stage # "request"
SelfTrusted == (Accepted /\ role = "Client") =>
    "Client" \in Effective /\ evidence # "invalid"
DelegationTrusted == (Accepted /\ role = "Agent") =>
    "Agent" \in Effective /\ evidence \notin {"badOA", "invalid"}
CommunityBound == Accepted =>
    evidence # "foreign" /\ (override => role \in local)
MembershipIndependent == stage \in {"served", "queued", "executed"} => access = "allowed"
LiveTrustCurrent == stage = "served" => role \in current /\ fresh
DeferredTrustCurrent == stage = "executed" => role \in current /\ fresh

\* Expected counterexamples demonstrate reachability.
NoSelf == ~(stage = "served" /\ role = "Client" /\ ~override)
NoAgent == ~(stage = "executed" /\ role = "Agent" /\ override)
NoRemoval == ~(stage = "queued" /\ role \notin current /\ fresh)
=====================================================================

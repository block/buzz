--------------------------- MODULE NipFi ---------------------------
\* The host selects current. local and configured snapshot admission. A second community has an independent list.
\* By symmetry, principal is the self signer or the owner of delegate.
\* Roles classify evidence only. Both admissions consult the same list.
\* HTTP and WS share admission. JWT is outside this model.
CONSTANT Fault
Roles == {"Client", "Agent"}
VARIABLES enabled, disabledSince, managementOK, other, local, configured,
          role, evidence, access, stage, current, fresh, fenced, enqueueOK
request == <<other, role, evidence, access>>
policy == <<enabled, disabledSince, managementOK>>
context == <<request, local, configured, policy>>
vars == <<context, stage, current, fresh, fenced, enqueueOK>>
Keys == {"principal", "delegate"}

Init ==
    /\ other \in SUBSET Keys
    /\ local = {}
    /\ configured = FALSE
    /\ enabled = FALSE
    /\ disabledSince = FALSE
    /\ managementOK = TRUE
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
    /\ enabled \/ Fault = "disabled-admit"
    /\ evidence # "invalid"
    /\ evidence # "foreign" \/ Fault = "audience"
    /\ evidence # "badOA" \/ Fault = "oa"
    /\ "principal" \in current
       \/ (Fault = "borrow" /\ "principal" \in other)
       \/ (Fault = "client" /\ role = "Client")
       \/ (Fault = "owner" /\ role = "Agent" /\ "delegate" \in current)
    /\ stage' = "live"
    /\ local' = current
    /\ configured' = enabled
    /\ UNCHANGED <<request, policy, current, fresh, fenced, enqueueOK>>

\* Actor denotes authority in the bound community at transaction time.
\* An operator who also holds roster authority may act in that capacity.
Actors == {"operator", "owner", "admin", "member"}
Pending == stage \in {"live", "queued"}
Mutable == stage = "request" \/ Pending
unchangedRequest == <<request, local, configured, stage, fresh, enqueueOK>>

Switch(actor) ==
    /\ Mutable
    /\ actor = "operator" \/ Fault = "community-switch"
    /\ enabled' = ~enabled
    /\ disabledSince' = (disabledSince \/ (Pending /\ enabled))
    /\ managementOK' = (actor = "operator")
    /\ UNCHANGED <<unchangedRequest, current, fenced>>

Edit(actor, key) ==
    /\ Mutable
    /\ enabled \/ Fault = "disabled-edit"
    /\ actor \in {"owner", "admin"}
       \/ (actor = "operator" /\ Fault = "operator-edit")
       \/ (actor = "member" /\ Fault = "member-edit")
    /\ current' = IF key \in current THEN current \ {key} ELSE current \cup {key}
    /\ fenced' = (fenced \/ (Pending /\ key = "principal" /\ key \in current))
    /\ managementOK' = (enabled /\ actor \in {"owner", "admin"})
    /\ UNCHANGED <<unchangedRequest, enabled, disabledSince>>

Enable == ~enabled /\ (\E actor \in Actors : Switch(actor))
Disable == enabled /\ (\E actor \in Actors : Switch(actor))
Add == \E actor \in Actors, key \in (Keys \ current) :
    /\ ~fenced \/ key # "principal"
    /\ Edit(actor, key)
Remove == \E actor \in Actors, key \in current : Edit(actor, key)
Regrant == fenced /\ "principal" \notin current
    /\ (\E actor \in Actors : Edit(actor, "principal"))

\* Earliest live deadline, including the owner's OA bound for Agent.
Expire ==
    /\ Pending /\ fresh
    /\ fresh' = FALSE
    /\ UNCHANGED <<context, stage, current, fenced, enqueueOK>>

LoseAccess ==
    /\ stage = "queued" /\ access = "allowed"
    /\ access' \in {"nonmember", "banned", "noChannel"}
    /\ UNCHANGED <<policy, other, local, configured, role, evidence, stage, current,
                   fresh, fenced, enqueueOK>>

\* Removal leaves the socket open throughout the trace (no notification).
\* A fence records that the captured generation no longer matches.
\* Snapshot the enqueue decision for the invariant. Live admission
\* expiry cannot undo it. Execution checks all durable gates atomically.
Listed == "principal" \in current
Trusted == enabled /\ Listed /\ ~fenced /\ ~disabledSince
Use ==
    /\ Pending
    /\ stage = "queued" \/ fresh \/ Fault = "expired"
    /\ stage' \in (IF stage = "live" THEN {"served", "queued"} ELSE {"executed"})
    /\ Trusted
       \/ (stage' = "served" /\ Fault = "cached" /\ ~Listed)
       \/ (stage' = "served" /\ Fault = "live-regrant" /\ Listed /\ fenced)
       \/ (stage = "queued" /\ Fault = "snapshot" /\ ~Listed)
       \/ (stage = "queued" /\ Fault = "regrant" /\ Listed /\ fenced)
       \/ (~enabled /\ Listed /\ stage' = "served" /\ Fault = "disabled-live")
       \/ (~enabled /\ Listed /\ stage' = "executed" /\ Fault = "disabled-release")
       \/ (disabledSince /\ Listed /\ ~fenced /\
           ((stage' = "served" /\ Fault = "live-switch") \/
            (stage' = "queued" /\ Fault = "enqueue-switch") \/
            (stage' = "executed" /\ Fault = "release-switch")) /\ enabled)
    /\ access = "allowed" \/ Fault = "grant"
       \/ (stage = "queued" /\ Fault = "permissions")
    /\ enqueueOK' = IF stage' = "queued"
                    THEN fresh /\ Trusted /\ access = "allowed"
                    ELSE enqueueOK
    /\ UNCHANGED <<context, current, fresh, fenced>>

Next == Enable \/ Disable \/ Add \/ Remove \/ Regrant \/ Admit \/ Expire \/ LoseAccess \/ Use
Spec == Init /\ [][Next]_vars

AuthoritySeparated == managementOK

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
NoDisabledEntry == ~(~enabled /\ Listed)
NoSelf == ~(stage = "served" /\ role = "Client")
NoAgent == ~(stage = "executed" /\ role = "Agent" /\ "delegate" \notin local)
NoExecutionAfterExpiry == ~(stage = "executed" /\ ~fresh)
NoRegrant == ~(stage = "queued" /\ fenced /\ "principal" \in current)
NoRemoval == ~(stage = "queued" /\ "principal" \notin current /\ fresh)
=====================================================================

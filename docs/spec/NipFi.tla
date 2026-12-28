--------------------------- MODULE NipFi ---------------------------
\* The host selects current. local and configured snapshot admission. A second community has an independent list.
\* By symmetry, principal is the self signer or the owner of delegate.
\* Roles classify evidence only. Both admissions consult the same list.
\* HTTP and WS share admission. JWT is outside this model.
CONSTANT Fault
Roles == {"Client", "Agent"}
VARIABLES enabled, disabledSince, managementOK, consumed, owner, available, other, local, configured,
          role, evidence, access, stage, current, fresh, fenced, enqueueOK
request == <<other, role, evidence, access, owner>>
policy == <<enabled, disabledSince, managementOK, consumed>>
context == <<request, local, configured, policy>>
vars == <<available, context, stage, current, fresh, fenced, enqueueOK>>
Keys == {"principal", "delegate"}

Init ==
    /\ other \in SUBSET Keys
    /\ local = {}
    /\ configured = FALSE
    /\ enabled = FALSE
    /\ disabledSince = FALSE
    /\ managementOK = TRUE
    /\ available = TRUE
    /\ consumed = FALSE
    /\ role \in Roles
    \* A conflict means any recorded owner for Client, a different one for Agent.
    /\ owner \in (IF role = "Client" THEN {"none", "conflict"}
                  ELSE {"none", "matching", "conflict"})
    \* Abstract signature, signer, lifetime and OA checks at admission.
    /\ evidence \in {"valid", "invalid", "foreign", "badOA"}
    /\ (evidence = "badOA" => role = "Agent")
    /\ access \in {"allowed", "nonmember", "banned", "noChannel"}
    /\ stage = "request"
    /\ current = local
    /\ fresh = TRUE
    /\ fenced = FALSE
    /\ enqueueOK = FALSE

\* Each decision reads authoritative state independently. A failed read
\* blocks the transition. Store its result for the decision invariant.
ReadState ==
    /\ available' \in BOOLEAN
    /\ available' \/ (Fault = "unavailable" /\ stage = "request")
       \/ (Fault = "unavailable-live" /\ stage = "live")
       \/ (Fault = "unavailable-release" /\ stage = "queued")

Admit ==
    /\ ReadState
    /\ stage = "request"
    /\ enabled \/ Fault = "disabled-admit"
    /\ owner # "conflict" \/ Fault = "owner-conflict"
    /\ evidence # "invalid" \/ Fault = "pairing"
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
unchangedRequest == <<available, request, local, configured, stage, fresh, enqueueOK>>

Switch(actor) ==
    /\ Mutable
    /\ actor = "operator" \/ Fault = "community-switch"
    /\ enabled' = ~enabled
    /\ disabledSince' = (disabledSince \/ (Pending /\ enabled))
    /\ managementOK' = (actor = "operator")
    /\ UNCHANGED <<unchangedRequest, current, fenced, consumed>>

\* Track the first Add(principal) receipt. Other edits use fresh command IDs.
\* Redelivery after removal would change the list if the receipt were lost.
Edit(actor, key, replay) ==
    /\ Mutable
    /\ enabled \/ Fault = "disabled-edit"
    /\ ~replay \/ Fault = "replay"
    /\ consumed' = (consumed \/ (key = "principal" /\ key \notin current))
    /\ actor \in {"owner", "admin"}
       \/ (actor = "operator" /\ Fault = "operator-edit")
       \/ (actor = "member" /\ Fault = "member-edit")
    /\ current' = IF key \in current THEN current \ {key} ELSE current \cup {key}
    /\ fenced' = (fenced \/ (Pending /\ key = "principal" /\ key \in current))
    /\ managementOK' = (~replay /\ enabled /\ actor \in {"owner", "admin"})
    /\ UNCHANGED <<unchangedRequest, enabled, disabledSince>>

Enable == ~enabled /\ (\E actor \in Actors : Switch(actor))
Disable == enabled /\ (\E actor \in Actors : Switch(actor))
Add == \E actor \in Actors, key \in (Keys \ current) :
    /\ ~fenced \/ key # "principal"
    /\ Edit(actor, key, FALSE)
Remove == \E actor \in Actors, key \in current : Edit(actor, key, FALSE)
Regrant == fenced /\ "principal" \notin current
    /\ (\E actor \in Actors : Edit(actor, "principal", FALSE))

ReplayAdd == consumed /\ "principal" \notin current /\ Edit("admin", "principal", TRUE)

\* Linking the signer after Client admission ends its authority. Linking
\* the principal does not change the signer of an Agent admission.
OwnerLink ==
    /\ Pending /\ role = "Client" /\ owner = "none"
    /\ owner' = "linkedLater"
    /\ UNCHANGED <<available, policy, other, local, configured, role, evidence, access,
                   stage, current, fresh, fenced, enqueueOK>>

\* Earliest live deadline, including the owner's OA bound for Agent.
Expire ==
    /\ Pending /\ fresh
    /\ fresh' = FALSE
    /\ UNCHANGED <<available, context, stage, current, fenced, enqueueOK>>

LoseAccess ==
    /\ stage = "queued" /\ access = "allowed"
    /\ access' \in {"nonmember", "banned", "noChannel"}
    /\ UNCHANGED <<available, policy, other, local, configured, role, evidence, owner, stage, current,
                   fresh, fenced, enqueueOK>>

\* Removal leaves the socket open throughout the trace (no notification).
\* A fence records that the captured generation no longer matches.
\* Snapshot the enqueue decision for the invariant. Live admission
\* expiry cannot undo it. Execution checks all durable gates atomically.
Listed == "principal" \in current
GrantCurrent == enabled /\ Listed /\ ~fenced /\ ~disabledSince
LiveCurrent == GrantCurrent /\ owner # "linkedLater"
Use ==
    /\ ReadState
    /\ Pending
    /\ stage = "queued" \/ fresh \/ Fault = "expired"
    /\ stage' \in (IF stage = "live" THEN {"served", "queued"} ELSE {"executed"})
    /\ (IF stage = "queued" THEN GrantCurrent ELSE LiveCurrent)
       \/ (Fault = "late-link" /\ owner = "linkedLater" /\ Listed /\ enabled)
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
                    THEN fresh /\ LiveCurrent /\ access = "allowed"
                    ELSE enqueueOK
    /\ UNCHANGED <<context, current, fresh, fenced>>

Next == Enable \/ Disable \/ Add \/ Remove \/ Regrant \/ ReplayAdd \/ OwnerLink
        \/ Admit \/ Expire \/ LoseAccess \/ Use
Spec == Init /\ [][Next]_vars

AuthoritySeparated == managementOK
StateAvailable == available

Accepted == stage # "request"
SelfTrusted == (Accepted /\ role = "Client") =>
    owner # "conflict" /\ "principal" \in local /\ evidence # "invalid"
DelegationTrusted == (Accepted /\ role = "Agent") =>
    owner # "conflict" /\ "principal" \in local /\ evidence \notin {"badOA", "invalid"}
CommunityBound == Accepted =>
    evidence # "foreign" /\ configured /\ "principal" \in local
MembershipIndependent == stage \in {"served", "executed"} => access = "allowed"
LiveTrustCurrent ==
    /\ (stage = "served" => LiveCurrent /\ fresh)
    /\ (stage \in {"queued", "executed"} => enqueueOK)
DeferredTrustCurrent == stage = "executed" => GrantCurrent

\* Expected counterexamples demonstrate reachability.
NoReleaseAfterLink == ~(stage = "executed" /\ owner = "linkedLater")
NoMatchingOwner == ~(stage = "served" /\ role = "Agent" /\ owner = "matching")
NoDisabledEntry == ~(~enabled /\ Listed)
NoSelf == ~(stage = "served" /\ role = "Client")
NoAgent == ~(stage = "executed" /\ role = "Agent" /\ "delegate" \notin local)
NoExecutionAfterExpiry == ~(stage = "executed" /\ ~fresh)
NoRegrant == ~(stage = "queued" /\ fenced /\ "principal" \in current)
NoRemoval == ~(stage = "queued" /\ "principal" \notin current /\ fresh)
=====================================================================

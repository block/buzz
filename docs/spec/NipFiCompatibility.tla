----------------------- MODULE NipFiCompatibility -----------------------
\* One protected HTTP assertion guard or WS upgrade, before handler/AUTH.
\* The serving Host is known. "unmapped" is a confirmed JWT miss, not
\* a resolver failure. All required dependencies are ready. "required"
\* combines the stored flag and the shadow rollout cohort.
CONSTANT Fault
VARIABLES mode, required, binding, policy, evidence, neighbor
request == <<mode, required, binding, policy, evidence>>
vars == <<request, neighbor>>
Policies == {"disabled", "empty", "configured"}
Bindings == {"mapped", "unmapped"}
Neighbors == [binding : Bindings, policy : Policies]
Init ==
    /\ mode \in {"off", "shadow", "enforce", "deny-protected"}
    /\ required \in BOOLEAN
    /\ binding \in Bindings
    /\ policy \in Policies
    /\ evidence \in {"ordinary", "jwt", "bad-jwt", "nostr", "bad-nostr"}
    /\ neighbor \in Neighbors

\* Only the other community changes. Check each local request against all
\* neighbor combinations, including those with a different JWT binding.
Next == UNCHANGED request /\ neighbor' \in Neighbors
Spec == Init /\ [][Next]_vars

\* aa6b70a7c: CommunityPolicy.effective_mode, Communities.resolve,
\* extract_bearer_token. Off and optional shadow pass through unchanged.
Legacy ==
    CASE mode = "deny-protected" -> "503"
      [] mode = "off" \/ (mode = "shadow" /\ ~required) -> "pass"
      [] OTHER -> IF binding = "unmapped" THEN "503"
                  ELSE CASE evidence = "ordinary" -> "401"
                         [] evidence = "jwt" -> "jwt"
                         [] OTHER -> "403"

\* Relay: with_virtual_evidence, resolve_with_virtual_issuer,
\* evaluate_attached_assertion. A configured list includes the candidate.
\* "bad-nostr" also represents a valid assertion by an unlisted key.
Virtual == evidence \in {"nostr", "bad-nostr"}
Current(other) ==
    LET local == IF Fault = "neighbor" THEN other ELSE [binding |-> binding, policy |-> policy]
        explicit == Virtual /\ Fault # "ignore-scheme"
        enforce == explicit \/ mode = "enforce" \/ (mode = "shadow" /\ required)
                   \/ (Fault = "force-empty" /\ local.policy = "empty")
        mapped == local.binding = "mapped"
        enabled == local.policy = "configured"
                   \/ (local.policy = "empty" /\ (explicit \/ Fault = "fallback-empty"))
    IN CASE mode = "deny-protected" /\ Fault # "skip-repair" -> "503"
         [] OTHER ->
             IF ~enforce THEN "pass"
             ELSE IF ~mapped /\ ~enabled THEN IF explicit THEN "403" ELSE "503"
             ELSE CASE evidence = "ordinary" -> "401"
                    [] evidence = "jwt" /\ mapped -> "jwt"
                    [] evidence = "nostr" /\ local.policy = "configured" -> "virtual"
                    [] OTHER -> "403"

Now == Current(neighbor)
\* Compare assertion-gate success separately from the exact denial class.
Passes(result) == result \in {"pass", "jwt", "virtual"}
OrdinaryAdmission == ~Virtual => (Passes(Now) = Passes(Legacy))
Fallback == mode # "deny-protected" /\ binding = "unmapped" /\ policy = "configured"
            /\ (mode = "enforce" \/ (mode = "shadow" /\ required))
OrdinaryResult == ~Virtual =>
    Now = (IF Fallback THEN IF evidence = "ordinary" THEN "401" ELSE "403" ELSE Legacy)
ExplicitResult == Virtual =>
    Now = (IF mode = "deny-protected" THEN "503"
           ELSE IF policy = "configured" /\ evidence = "nostr" THEN "virtual" ELSE "403")
Repair == mode = "deny-protected" => Now = Legacy
Independent == \A other \in Neighbors : Now = Current(other)

\* The first two witnesses recreate the old empty-list regression.
NoMissingChange == ~(policy = "empty" /\ evidence = "ordinary" /\ Legacy = "503" /\ Now = "401")
NoBearerChange == ~(policy = "empty" /\ evidence = "jwt" /\ Legacy = "503" /\ Now = "403")
NoOffChange == ~(mode = "off" /\ policy = "disabled" /\ Virtual /\ Legacy = "pass" /\ Now = "403")
NoShadowChange == ~(mode = "shadow" /\ policy = "empty" /\ Virtual /\ Legacy = "pass" /\ Now = "403")
NoUnmappedChange == ~(mode = "enforce" /\ policy = "disabled" /\ Virtual /\ Legacy = "503" /\ Now = "403")
NoNewIssuer == ~(mode = "enforce" /\ binding = "mapped" /\ Legacy = "403" /\ Now = "virtual")
NoVirtualOnly == ~(mode = "enforce" /\ binding = "unmapped" /\ Legacy = "503" /\ Now = "virtual")
=========================================================================

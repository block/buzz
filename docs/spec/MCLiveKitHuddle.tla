--------------------------- MODULE MCLiveKitHuddle ---------------------------
(* Model values for docs/spec/MCLiveKitHuddle.cfg.  Agent g1 is in        *)
(* community c1 and owned by h1.  Both humans are in both communities: h2  *)
(* is the non-owner who must not reach the agent's ear, and every c2       *)
(* admission is an outsider that must never share a room with c1.         *)
EXTENDS LiveKitHuddle
CONSTANTS h1, h2, g1, c1, c2
MCOwner == [g \in {g1} |-> h1]
MCInitAuth == [k \in Keys |-> (IF k = g1 THEN {c1} ELSE {c1, c2}) \cap Communities]
=============================================================================

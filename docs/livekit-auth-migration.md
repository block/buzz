# Huddle authorization coverage migration

LiveKit replaces the audio WebSocket and mesh transport. The replacement tests
exercise HTTP admission, current database authority and RoomService eviction;
they do not preserve the removed transport's frame ordering or socket ownership.
The inventory at the pre-deletion relay head contains 105 `test` attributes in
`audio/handler.rs`, including transport tests, rather than 82 independent auth
rules.

All paths below are relative to `crates/buzz-relay/src/livekit/`.

| Legacy guarantee / test families | Replacement |
|---|---|
| `huddle_join_needs_a_write_role`, `fix_4b_parent_membership_lost`, huddle link deletion; parent and child guest/absent roles | `authorization_tests`: real HTTP parent/child role table, missing/forged hint, announce parent, commit-time role and link changes |
| `f2a`/`f2b`/`f2c` archive refusal and `cw5` auto-add rollback / concurrent external membership | Same journey pauses before membership locks, archives either scope or inserts a guest membership; denied requests mint nothing and preserve independently written membership |
| `audio_token_owner_decides_agent_admission`, failed owner linking, banned owner, known-agent fallback | Owner journey: token owner membership, owner ban, conflicting stored owner, owner guest, successful owner link, and refusal when a known agent omits its owner proof |
| Pairing mismatch, deny entry, restore, already expired session, `b1`, `w9`, `cw5`, final-admission ban | FI journey: verifier boundary with real pairing/policy/DB/HTTP; mismatched key, expired assertion, active deny, restoring map, deny/expiry/ban after precheck, expiry at participant-commit barrier; no auto-add or mint on refusal |
| `quiescing_community_rejects_join` | HTTP request while quiescing with channel row lock held; admission must refuse without waiting for the row |
| Body/proof binding and replay | `postgres_tests::http_join_checks_body_replay_and_current_write_role`, using signed NIP-98 requests through the router |
| Issuer-scoped revoke, owner deny, absent deny, restoration, fresh token/cutoff, off/shadow | `sweep_postgres_tests::sweep_requires_exact_main_dependencies_and_owner_fi_authority`; evaluates actor and owner, issuer separation, cutoff and required policy against current authority |
| Parent link removed after admission | `parent_postgres_tests::sweep_rechecks_parent_link_for_existing_members` |
| Expiry after admission, invalid dependent, retirement, remove failure | `postgres_tests`, `renewal_tests` and `sweep_tests`: protected deadline, exact main identity, frozen renewal exclusion, retry of failed removals |
| `48101` generation, one leave/end, stale notifications | `lifecycle_tests` journey called from `postgres_tests`: verified webhook, room/participant SID, duplicate and stale deliveries, absent seats, room end; grants themselves create no join event |
| Remote lease CAS/release, ingress/owner mesh confirmation, bootstrap roster/delta ordering | Retired with mesh huddle ownership. LiveKit owns room membership and media transport. The relay has no equivalent peer-registration or remote-confirm step. |
| Audio socket budget, bounded send/flush, close handshake, cancellation while sending, exact audio denial frames, NIP-42 challenge | Retired with the audio WebSocket. Shared root WebSocket tests remain; huddle control uses body-bound HTTP and LiveKit media. HTTP denial classes are governed by shared NIP-FI HTTP tests. |
| Audio-specific shadow log ordering and one terminal frame under concurrent registry scans | Retired with the audio socket registry. Shared HTTP policy/shadow tests remain; current seat authority is rechecked by the sweep. |

RoomService and issuer verification are external boundaries. Database writes,
NIP-98 proofs, route authorization, owner linking, transaction fences and minting
remain real. These tests are not live-server timing evidence; the pinned LiveKit
E2E suite supplies that separately.

The admission pool regression sends eight concurrent HTTP joins with pools of
one and four connections, for humans and FI agents. Shared owner-link prechecks
finish before the admission transaction; final membership and effective-ban
reads use its connection. The owner journey also removes relay membership after
prechecks while admission is paused, and the FI journey inserts a ban there.
Both must refuse before minting.

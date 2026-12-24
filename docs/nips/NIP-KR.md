# NIP-KR — Permanent agent key revocation

Draft. The name and kind number `4612` are provisional.

An active member can permanently block one owned agent key in one community.
The decision applies to the key across all issuers and admission paths.
A [grant withdrawal](https://github.com/block/buzz/pull/10374) ends authority
under a particular grant. An [issuer disconnect](NIP-FI.md#trust-removal)
can leave other issuers in effect. [Archiving](NIP-IA.md) changes visibility.
None of these operations can clear a key revocation.

## Request

Use a signed NIP-01 event with empty content. For example, the unsigned
fields below omit the standard owner public key and timestamp.

```json
{
  "kind": 4612,
  "tags": [
    ["p", "<agent public key in lowercase hex>"],
    ["aud", "chat.example"],
    ["reason", "compromised"]
  ],
  "content": ""
}
```

* The relay MUST verify the event ID and signature. The signer MUST be the
  authenticated principal with global user write access. A development
  identity header, scoped token, scheduled message or agent assertion cannot
  authorize this operation.
* The request MUST contain one `p` tag and one `aud` tag. Each tag has
  exactly two elements. The target MUST be a valid 32-byte public key and
  MUST differ from the signer. The audience is the exact normalized authority
  of the host that resolved the community. Use lower case, omit the scheme
  and path, and retain any non-default port. Never accept an alternate host
  from the event as an instruction to switch communities.
* The optional `reason` tag may appear once. It accepts `compromised` (the
  default) or `retired`. Reject other tags, including `expiration`.
* The relay MUST check the existing community owner binding for the target.
  A signature proves authorship only. Missing, conflicting or self-created
  evidence in a request cannot establish authority. The signer MUST be an
  active, unrestricted human member. Revoke even the sole community owner
  immediately. Keep the ownership record. Never transfer a role or promote
  another member during revocation.

## Persistence and enforcement

Serialize owner changes, grants and scheduled sends with the decision.
On first acceptance, commit the permanent denial, original signed event,
updated signed membership list for a direct member, schedule cancellation
and one audit entry together. The denial makes direct membership inactive.
Exclude the key from active membership reads and future signed lists.
Revocation leaves the original role, grants, join policy acceptance, owner
link and previous signatures intact. After commit, send the updated list
to live subscribers. Delivery does not confirm enforcement.

Account cleanup can remove membership, join policy acceptance and other
account data. It MUST retain the permanent denial and the original signed
decision. Purge these two records with the community.
Reject NIP-09 deletion of the decision. A moderator unban cannot reverse it.

A unique community and agent pair selects the canonical event. A retry,
including a newly signed retry, MUST recheck authority and resume the same
decision. It MUST NOT replace the reason or append another audit entry.
Authenticated members can retrieve the signed event by ID. A kind and
`#p` query uses the mention index. Account cleanup can remove that index
entry while the signed decision remains available by ID.
A closed relay MUST apply its membership policy to reads.

Deny admission before any direct membership or [NIP-OA](NIP-OA.md) grant
can authorize the key. Apply the same denial to NIP-FI, HTTP, Git, Blossom
and delayed work. Check the writer database on socket admission after
registration. Close matching sockets, including idle subscribers, on every
replica. Each socket binds one authenticated identity. Other agents and
the owner retain their own sessions. A release that holds the pending
schedule row can finish before revocation commits. Cancellation prevents
a later release from claiming that generation.

## Receipt

Require the NIP-11 extension `agent-key-revocation-v1` before submission.
After all serving replicas enforce the decision, the relay replies with

```json
["OK", "<submitted event ID>", true, "revoked:<canonical event ID>"]
```

A client MUST verify the submitted ID and the exact receipt. If the canonical
ID differs, fetch the canonical event by its ID. Verify its ID,
signature, owner, target and audience. Generic event acceptance, storage,
or notification delivery alone cannot confirm enforcement.

If any serving replica has yet to acknowledge the decision, return
`OK false` with `error: replica enforcement incomplete, retry` after the
deadline. The denial remains durable. A lost reply can have the same result.
Retry with the same owner and target. Database failures must fail closed.
Confirmation cannot retract data already read, bytes sent, or work that
committed before revocation. It cannot disable a key in another community.

## Recovery after revoking a community owner

Community ownership alone cannot authorize an operator request. A
community revocation cannot disable a separate deployment operator
credential. Secure that credential separately. Deletion, archive,
policy changes and transfer retain their existing operator checks.

An independent operator signs a NIP-98 request to
`POST /operator/communities/transfer`. Supply the `community_id`, the
revoked key as `expected_owner_pubkey` and a clean `new_owner_pubkey`.
The existing transfer checks the stored owner and demotes that record
to member. The old key stays inactive. It never signs the transfer.
Update stale owner configuration before restart. Without an independent
operator, owner actions can remain unavailable indefinitely.

## Operator procedure for this draft

1. Apply the additive migration. Upgrade every community deletion executor
   before enabling writes. Follow the [database checklist](../database.md#checklist-adding-a-tenant-owned-community_id-table).
2. Use a fixed set of exclusive replica slots. Configure the same complete
   `BUZZ_KEY_REVOCATION_ROSTER` on every replica, for example `east,west`.
   Set `BUZZ_KEY_REVOCATION_REPLICA` to the local slot. Stop the previous
   occupant before reusing a slot. Include all serving processes. The relay
   cannot detect an omitted process or two processes sharing a slot.
3. Leave `BUZZ_ACCEPT_AGENT_KEY_REVOCATIONS=false` during rollout. Verify
   every serving replica has the new binary and the correct roster. Only
   then enable intake. Do not enable it in a mixed or elastic fleet.
4. The writer database records the roster and a strictly increasing
   community epoch under the admission lock. Peers poll
   every 500 ms after a random initial delay. On database failure they
   double the interval up to eight seconds. They invalidate local
   restrictions and request socket closure.
   Each slot acknowledges the exact epoch and canonical ID after the connection
   registries drain. The final acknowledgement sets `enforced_at`. There
   is no high-water mark that can skip an earlier uncommitted decision.
   A slot with a different roster still closes sockets. It skips the
   cache reset, scheduler wake and acknowledgement until the roster matches.
   No timeout counts as a vote. Restore a failed slot with its original
   configuration. Drain pending decisions before changing the roster.
5. To stop intake, disable the switch and restart with the roster intact.
   Keep enforcement and polling active. Never restore a binary that ignores
   durable denials. Check `RELAY_OWNER_PUBKEY` before restarting. A revoked
   proposed owner fails bootstrap. With `BUZZ_REQUIRE_RELAY_MEMBERSHIP=true`
   that prevents startup. Otherwise the relay reports degraded startup.

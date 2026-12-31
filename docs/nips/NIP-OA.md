# NIP-OA

## Owner Attestation

`draft` `optional`

This NIP defines an optional `auth` tag by which an owner key authorizes an agent key to publish events under the agent's own authorship.

## Motivation

NIP-26 defines a sound Schnorr-signature mechanism for proving that one key authorized another key subject to explicit conditions.
NIP-26 assigns the event to the delegator semantically, and that semantic MUST NOT be reused for agent provenance.
This NIP reuses NIP-26 as prior art for the credential format and signing flow and defines the credential as authorization evidence only.
A valid `auth` tag is a reusable capability: the same tag MAY appear on multiple events by the same agent key provided each event satisfies the conditions.
An event that includes a valid `auth` tag remains authored by `event.pubkey`.

## Non-Goals

This NIP does not define impersonation.
This NIP does not define key derivation.
This NIP does not define relay-side author rewriting.

## The Tag

Events MAY include zero or one `auth` tag.
If an event contains more than one `auth` tag, verifiers and clients MUST treat the event as having no valid `auth` tag.
Agents MAY publish events without an `auth` tag.
Agents that require provenance to be respected by verifiers SHOULD include a valid `auth` tag.
The `auth` tag MUST contain exactly four elements:

```json
["auth", "<owner-pubkey-hex>", "<conditions>", "<sig-hex>"]
```

- `<owner-pubkey-hex>`: 64-character lowercase hex encoding of the owner's 32-byte x-only public key as defined in BIP-340.
- `<conditions>`: UTF-8 string containing zero or more clauses separated by `&`.
- `<sig-hex>`: 128-character lowercase hex encoding of the 64-byte Schnorr signature.

An `auth` tag with fewer or more than four elements is malformed and MUST be rejected.

The signing preimage is the UTF-8 byte sequence of `nostr:agent-auth:` || `event.pubkey` || `:` || `<conditions>`.
The domain separator string is exactly `nostr:agent-auth:`.
The signed message is `SHA256(preimage)`.
The owner MUST produce `<sig-hex>` as a BIP-340 Schnorr signature over the signed message with the owner's secret key.

Each clause in `<conditions>` MUST be one of:

- `kind=<decimal>`
- `created_at<unix-timestamp`
- `created_at>unix-timestamp`

The `<conditions>` string MUST be either the empty string or a non-empty ASCII string of the form `clause` or `clause&clause&...`.
Whitespace is not permitted anywhere in `<conditions>`.
Empty clauses are invalid.
Clause names and operators are case-sensitive and MUST appear exactly as specified above.
A trailing `&`, a leading `&`, or `&&` is malformed and MUST be rejected.

The decimal encoding in a clause MUST be canonical base-10 with no leading zeroes except `0`.
Values in `kind=` clauses MUST be in the range `0` to `65535`.
Values in `created_at<` and `created_at>` clauses MUST be in the range `0` to `4294967295`.
An empty `<conditions>` string imposes no additional event constraints.
Verifiers MUST evaluate every clause.
Verifiers MUST reject an `auth` tag that contains an unsupported clause, malformed decimal encoding, invalid public key, or invalid signature.
If `<owner-pubkey-hex>` equals `event.pubkey`, the `auth` tag is invalid and MUST be rejected.
An event satisfies `kind=<n>` if and only if `event.kind = n`.
An event satisfies `created_at<t` if and only if `event.created_at < t`.
An event satisfies `created_at>t` if and only if `event.created_at > t`.
Clause order is part of the signed preimage and verifiers MUST use the exact `<conditions>` string from the tag when verifying the signature.
Implementers MUST NOT reorder, deduplicate, normalize, or canonicalize the `<conditions>` string before computing the preimage.
Verifiers MUST NOT reinterpret a valid `auth` tag as an identity override.

## Ownership Chains

An owner MAY itself be an agent and MAY authorize child agents by signing their `auth` tags with its own key, using the unchanged tag format and signing preimage above. An agent MAY publish its owner-signed `auth` tag on its signed `kind:0` metadata event to make its own ownership discoverable.

A verifier MAY resolve ancestry by following each owner's `kind:0` event and its `auth` tag. Each event's `id` and `sig` MUST be valid for that owner's pubkey, and each tag MUST satisfy the NIP-OA rules against the event carrying it. Verifiers MUST reject cycles and MUST bound resolution depth and work. Missing or invalid evidence MUST NOT be interpreted as proof that a key is a root.

An ownership chain does not transfer authorship or resource privileges. Relay admission through such a chain is defined separately by [NIP-AA](NIP-AA.md#relay-verification-algorithm).

## Relay Behavior

Relays require no changes to support this NIP.
Relays MAY store, index, and forward the `auth` tag as any other event tag.
Relays MUST NOT rewrite event authorship on the basis of an `auth` tag.
Relays MUST NOT be required to verify an `auth` tag.

## Client Behavior

Clients MUST validate the event according to the core Nostr event rules, including that `id` and `sig` are valid for `event.pubkey`, before treating an `auth` tag as verified provenance.
A valid `auth` tag on an otherwise invalid event does not establish provenance.
Clients that process an `auth` tag SHOULD verify the owner signature and the conditions against the event.
Clients MUST treat the agent key in `event.pubkey` as the only author key for the event.
Clients MUST NOT display the owner key as the author of the event solely because of a valid `auth` tag.
Clients MUST NOT merge the event into owner-authored timelines, author indexes, or pubkey-filtered results for the owner solely because of a valid `auth` tag.
Clients SHOULD display provenance only when the `auth` tag verifies successfully, and any such display MUST be clearly distinguished from authorship (for example, "authorized by \<owner\>").
Clients SHOULD ignore an invalid `auth` tag for protocol purposes.
Clients MUST NOT display owner provenance when the `auth` tag is invalid.

## Removal

A relay that records an agent's owner from this tag uses the first verified owner it recorded for the agent in that community, never a delegate, profile text or a tag in the request.
That owner MAY remove the agent from a channel with kind `9001` when the owner is an active owner, admin or member of that channel, even when the agent holds the owner role there.
A guest or `writer` owner MAY NOT remove an agent that holds the owner role.
When the agent is the channel's last owner, the relay MUST make the signer an owner and remove the agent in the same write, after rechecking both roles under the channel's membership serialization.
The relay makes no one an owner in a channel whose membership a membership authority signs ([NIP-MA](NIP-MA.md)); there the kind `9001` is only a request.
The agent itself still cannot leave as the last owner.
A banned or revoked signer is refused; the agent being banned does not prevent its removal.

When an agent with a recorded owner creates a stream or forum with kind `9007`, the relay adds that owner as a co-owner in the same write.
This rule does not apply to DMs, groups or channels with a membership authority.
If the relay cannot add the required co-owner, it MUST refuse creation and store nothing.
Once the person who owns the agent has been a member of a private channel, the relay MUST refuse a kind `9002` signed by the agent to make that channel open, even after the person leaves.

## Delegation

A relay MAY let an agent's recorded owner delegate a role on the agent to a group.
The owner is the key in the agent's `auth` tag, which the relay records the first time the agent authenticates with it.
The owner signs a kind `30181` grant, and the signed grant is the record.
A grant never changes the agent's owner or its sessions.

There are two roles: `admin` and `use`, and `admin` covers `use`.
An agent's recorded owner MAY grant `use` to many groups and `admin` to at most one non-deleted group at a time.
The agent's host enforces what each role allows within the agent.
The relay enforces only channel placement by the `admin` group (see [Placement](#placement)).

### Grant

```json
{
  "kind": 30181,
  "pubkey": "<owner pubkey>",
  "content": "",
  "tags": [
    ["d", "<agent pubkey>:admin:<group id>"],
    ["p", "<agent pubkey>"],
    ["role", "admin"],
    ["a", "39000:<relay pubkey>:<group id>"],
    ["state", "active"]
  ]
}
```

`d` is `<agent pubkey>:<role>:<group id>`, so the address `(30181, <owner pubkey>, d)` holds one grant per agent, role and group.
`p` is the agent's pubkey in lowercase hex.
`role` is `admin` or `use`.
`a` names the group by the address of its relay-signed kind `39000` event on this relay.
`state` is `active` or `retired`.
Each of these tags MUST appear exactly once, and `content` MUST be empty.
`p`, and the `e` of a retirement, MUST be 64 lowercase hex characters, the form `d` and tag filters compare against.
Relays ignore other tags.
Publishers SHOULD sign with a `created_at` later than the grant they replace.

### Retire

Retirement is the only way to revoke a grant.
The owner publishes the same `d` with `state` `retired` and an `e` tag naming the id of the grant it retires.
Relays MUST refuse a NIP-09 deletion request for kind `30181`, by `e` or by `a`.
An active grant MUST NOT carry an `e` tag.

```json
{
  "kind": 30181,
  "pubkey": "<owner pubkey>",
  "content": "",
  "tags": [
    ["d", "<agent pubkey>:admin:<group id>"],
    ["p", "<agent pubkey>"],
    ["role", "admin"],
    ["a", "39000:<relay pubkey>:<group id>"],
    ["state", "retired"],
    ["e", "<id of the current grant>"]
  ]
}
```

Naming the grant means a delayed or retried retirement cannot retire a newer grant.
Granting the same group again publishes a new active grant at the same `d`.
To move `admin` from group A to group B, the owner retires A's grant and then grants B, so for a moment no group holds `admin`.

### Relay Checks

The relay validates grant tags before applying the storage checks:

1. The tags are as above, and `a` names this relay's key.
2. An exact resend of a grant the relay already stored is answered before the checks below.
   A resend of the current grant is acknowledged as a duplicate; a resend of one that was replaced or deleted is refused.
3. For an active grant, the signer is the agent's recorded owner.
   A retirement skips this check because it can only replace a grant at the signer's own address.
4. For an active grant, the signer is not itself an agent: it has no recorded owner on the relay, and the NIP-FI admission, if any, names no other owner.
   A retirement skips this check, so the owner can still revoke.
5. For an active grant, the group exists in this community, is a group, and is neither archived nor deleted.
   A retirement skips this check, so the owner can still revoke a grant whose group is gone.
6. For an active `admin` grant, no other non-deleted group holds an active `admin` grant for the agent from this owner.
   An archived group's grant still holds the slot. A deleted group's grant does not block a new one.
7. For a retirement, `e` names the current grant at its address.
8. The relay refuses a new active grant if a NIP-FI disconnect fences the admission used to publish it.

The grant validation and storage checks return `OK false` with `invalid: kind 30181: <reason>` on refusal.
So does a grant that loses a same-second tie with the current grant at its address.
A NIP-FI fence refusal uses `restricted: authorization denied`.

A relay MAY stop accepting new active grants without withdrawing grants it already stored.
It MUST still accept retirements that pass the other checks.

### Lifecycle

A grant gives placement only while its owner passes the relay's ban, relay membership and pubkey allowlist checks.
Membership is required when the relay or the community requires it. An allowlist entry is required when the relay enables the allowlist.
A grant suspended for any of these checks can give placement again once its owner passes them, subject to the other placement checks.
A timed-out owner can still publish a retirement. A timeout blocks new active grants and leaves existing grants in effect.
A grant gives placement only while its signer is not an agent.

The relay fences admin delegation using the admission that carried the active grant, following [NIP-FI Deferred actions](NIP-FI.md#deferred-actions) and [NIP-SL](NIP-SL.md#release).
A matching disconnect of the signer by the admitting issuer permanently disables that grant revision for channel placement and removal, even after the relay prunes the disconnect record.
A new active grant published under an eligible admission can restore delegation at the same address. The disabled revision stays disabled.
When the community's effective mode enforces NIP-FI, an `admin` grant accepted without NIP-FI stops authorizing placement and removal.
The effective mode includes the relay mode, the community's stored requirement, and the shadow rollout cohort.
The owner can restore delegation by publishing a new active grant from a NIP-FI session. Retirements skip the grant admission checks.
The durable disable applies to the relay's admin placement and removal checks. A `use` grant stays readable until the owner retires it or their account is deleted.

Deleting the owner's account deletes their grants.
Deleting only the agent's account leaves its grants stored.
They have no effect while the agent is gone. If the same owner enrolls the key again, a stored grant can apply when it still passes the placement checks.
The owner can still retire those grants after the agent is deleted.

### Reading Grants

Community members read an agent's grants with `{"kinds":[30181],"#p":["<agent pubkey>"]}` and a group's grants with `{"kinds":[30181],"#a":["39000:<relay pubkey>:<group id>"]}`.
Readers MUST use the current grant at an address, check its `state`, and verify that its `pubkey` matches the agent's current recorded owner on that relay.

### Placement

Under an agent's `owner_only` channel-add policy, its recorded owner, or a current owner, admin or member of the roster of the group holding its active `admin` grant, MAY add it through a kind `9000` invite or as an initial member in kind `9007`.
Under `anyone`, anyone may add the agent, and under `nobody`, no one but the agent may, so the grant changes neither.
The grant does not reach two other adds, where `owner_only` still means only the owner: adding the agent to a group DM, and the default-channel join when someone admits it to the community.
The `use` role grants no placement.
Guests and writers on the `admin` group's roster get neither placement nor removal.
The destination channel's normal access rules still apply.

Removal does not depend on the channel-add policy.
An owner, admin or member on the `admin` group's roster MAY remove the agent with kind `9001` from a channel they are an active member of, whatever the agent's policy and even when the agent is a channel admin there, as the owner may.
Only a channel owner, or the agent's owner as in [Removal](#removal), may remove the agent when it is a channel owner, and no one else may remove the last owner.
The admin group never removes the agent from a DM.

The relay reads the current `admin` grant, its group and the actor's roster row inside the membership write's transaction, and holds them until the write commits.
A retirement, archive or roster removal that commits first therefore always takes effect.
The relay serializes the NIP-FI check with durable disconnect recording.

Archiving or deleting a group writes nothing to its grants.
While a group is archived or deleted, its grants give no placement.
Restoring the group brings placement back when the grant and its owner still pass the placement checks.
Existing channel memberships follow the channel's normal rules.

A host that gates on a role, such as a mention by a `use` group's members, MUST check the current grant and its owner and state, then check the group's live roster without caching rosters.
An archived or deleted group gives no access.

## Security Properties

The owner key and the agent key are independent keys.
Compromise of the agent secret key MUST NOT imply compromise of the owner secret key.
Compromise of the agent secret key permits only signatures by the compromised agent key.
Owners SHOULD bound authorization lifetime with a `created_at<...` clause when revocation latency matters.
Owners MAY revoke future authorization by refusing to issue new `auth` tags.
A `created_at<...` or `created_at>...` clause constrains the event's self-declared `created_at` field, which the agent controls.
These clauses do not enforce wall-clock expiry; a misbehaving agent can backdate `event.created_at` to satisfy an expired window.
Relays or clients that require wall-clock freshness MUST enforce it independently of this NIP.
Verification MUST NOT depend on the verifier's local clock, receipt time, or relay storage time.

## Privacy Considerations

Including an `auth` tag intentionally links the owner key and the agent key.
Verifiers MAY correlate all events that reuse the same owner key and agent key pair.
Agents that omit the `auth` tag avoid this disclosure but also omit the provenance claim defined by this NIP.

## Test Vectors

The following vector uses `owner_secret = 0000000000000000000000000000000000000000000000000000000000000001`.
The corresponding `owner_pubkey` is `79be667ef9dcbbac55a06295ce870b07029bfcdb2dce28d959f2815b16f81798`.
The following vector uses `agent_secret = 0000000000000000000000000000000000000000000000000000000000000002`.
The corresponding `agent_pubkey` is `c6047f9441ed7d6d3045406e95c07cd85c778e4b8cef3ca7abac09b95c709ee5`.

```text
conditions=kind=1&created_at<1713957000
preimage=nostr:agent-auth:c6047f9441ed7d6d3045406e95c07cd85c778e4b8cef3ca7abac09b95c709ee5:kind=1&created_at<1713957000
sha256(preimage)=08cdecd55af4c28d3801fd69615dcf5cc04fab3bc134b38a840bf157197069a6
auth_sig=8b7df2575caf0a108374f8471722b233c53f9ff827a8b0f91861966c3b9dd5cb2e189eae9f49d72187674c2f5bd244145e10ff86c9f257ffe65a1ee5f108b369
tag=["auth","79be667ef9dcbbac55a06295ce870b07029bfcdb2dce28d959f2815b16f81798","kind=1&created_at<1713957000","8b7df2575caf0a108374f8471722b233c53f9ff827a8b0f91861966c3b9dd5cb2e189eae9f49d72187674c2f5bd244145e10ff86c9f257ffe65a1ee5f108b369"]
tag-bytes-hex=5b2261757468222c2237396265363637656639646362626163353561303632393563653837306230373032396266636462326463653238643935396632383135623136663831373938222c226b696e643d3126637265617465645f61743c31373133393537303030222c223862376466323537356361663061313038333734663834373137323262323333633533663966663832376138623066393138363139363663336239646435636232653138396561653966343964373231383736373463326635626432343431343565313066663836633966323537666665363561316565356631303862333639225d
```

## Signed Event Example

```json
{
  "id": "d892a65e7677e0554ebb70ee16deeb6a0727dba46450fb4bc001291d7bff971b",
  "pubkey": "c6047f9441ed7d6d3045406e95c07cd85c778e4b8cef3ca7abac09b95c709ee5",
  "created_at": 1713956400,
  "kind": 1,
  "tags": [
    [
      "auth",
      "79be667ef9dcbbac55a06295ce870b07029bfcdb2dce28d959f2815b16f81798",
      "kind=1&created_at<1713957000",
      "8b7df2575caf0a108374f8471722b233c53f9ff827a8b0f91861966c3b9dd5cb2e189eae9f49d72187674c2f5bd244145e10ff86c9f257ffe65a1ee5f108b369"
    ]
  ],
  "content": "owner-attested agent event",
  "sig": "7fd38992b70b5e9e113644e51b4c8ee2227f3bdd402b1855f8786c0600394ab3ec2621742a7bad0b0000b93d4d1ae6e39525f286a3c1029f43f46c3359a6c76f"
}
```

## Invalid Test Vectors

Verifiers MUST reject each of the following:

- An event containing two `auth` tags.
- An `auth` tag with fewer or more than four elements.
- An `auth` tag whose `<conditions>` string is `kind=1&` (trailing delimiter).
- An `auth` tag whose `<conditions>` string is `kind=01` (leading zero).
- An `auth` tag whose `<owner-pubkey-hex>` equals `event.pubkey` (self-attestation).
- An otherwise well-formed `auth` tag attached to an event whose Nostr `id` or `sig` is invalid.

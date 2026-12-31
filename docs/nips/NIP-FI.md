NIP-FI
======

Federated identity authorization — stateless core
---------------------------------------------------

`draft` `optional` `relay`

**Protocol dependencies**: NIP-01, NIP-42, NIP-98, and [NIP-OA](NIP-OA.md) for virtual issuer delegation.

The key words "MUST", "MUST NOT", "REQUIRED", "SHOULD", "SHOULD NOT", and
"MAY" in this document are to be interpreted as described in BCP 14 (RFC 2119
and RFC 8174) when, and only when, they appear in all capitals.

## Abstract

NIP-FI authorizes a Nostr key when an identity assertion names the same key
that the client proves through NIP-42 or an accepted HTTP possession proof.
The relay verifies JWT assertions offline against configured per-issuer JWKS
snapshots. An optional [relay virtual issuer](#relay-virtual-issuer) verifies
signed Nostr assertions when the operator enables the feature and the
resolved community trusts the signing principal.
A relay that executes deferred actions also keeps durable revocation state.

This NIP defines the assertion contract, verification, session lifetime, the
authority for managing the virtual issuer, and an authenticated issuer→relay
disconnect API for external issuers. Enrollment, rotation, upstream revocation
decisions, identity↔key registry, one-identity one-key enforcement, audit, and
directory integration are outside this spec.

## Terms

- **identity** (`i`): the exact tuple `(iss, sub)` returned by assertion
  validation.  Email, display name, opaque user ID, and a bare `sub` are not
  identities.  Equal `sub` values under different `iss` values are distinct
  identities.  [FI-TRACE-CROSS-DOMAIN-COLLISION]
- **actor** (`k`): the 32-byte public key returned by possession-proof validation.
- **assertion**: evidence binding `i` to `k`, either a compact JWS or a signed
  Nostr event under the relay virtual issuer profile.
- **assertion issuer**: the authority whose policy determines whether an
  assertion is valid. An external issuer authenticates subjects and mints
  JWTs. The virtual issuer verifies signed Nostr events using the resolved
  community's allowlist and the operator's enablement policy.
- **community**: the tenant resolved from a connection's `Host`.  A community
  has one canonical host URI, which is its assertion audience. Its policy
  names the external issuers and virtual issuer keys it trusts.

## Assertion contract

A JWT assertion is a compact JWS carrying the following claims.

### Required claims

| Claim | Type | Semantics |
|---|---|---|
| `iss` | string | Exact issuer URI.  The relay selects an issuer policy by exact match; no normalization is applied. |
| `sub` | string | Opaque, stable, non-reassignable subject identifier for the account lifetime.  Never an email address or display name. |
| `nostr_pubkey` | string | Lowercase hexadecimal encoding of exactly one 32-byte Nostr public key.  Other encodings deny. |
| `aud` | string or array | Audience.  MUST be present.  The configured audience value for each community MUST be that community's canonical host URI, following the resource-indicator practice in RFC 8707.  One community MUST map to one canonical audience value; distinct communities MUST NOT share an audience value.  The relay MUST require the assertion audience to exactly match the expected audience of the community resolved from the connection's `Host`; issuer policy selection by `iss` MUST NOT broaden this community binding. |
| `iat` | NumericDate | Issuance time. |
| `exp` | NumericDate | Expiry time.  MUST be finite.  The deployment MUST configure a positive finite maximum TTL; the relay enforces both the token `exp` and the configured `maximum_assertion_age`. |

### Optional claims

| Claim | Type | Semantics |
|---|---|---|
| `nbf` | NumericDate | Not-before time.  When present, the relay enforces `nbf <= now + skew`. |

### Token type

JWT policy selects exactly one token class before parsing claims:

- **Dedicated NIP-FI assertion**: a dedicated assertion whose protected `typ`
  is exactly `nip-fi+jwt` (a human assertion) or exactly `nip-fi-agent+jwt`
  (an agent assertion; see "Agent keys").  The `typ` value, not any claim,
  determines which of the two an assertion is.
- **`at+jwt` access token**: a resource access token whose protected `typ` is
  exactly `at+jwt`.  When this class is selected:
  - The assertion MUST contain a non-empty `client_id` claim.
  - The issuer policy MUST name exactly one authenticated marker claim and two
    non-empty, disjoint value sets: one for resource-owner subjects and one for
    client-subject tokens.  A token whose marker value matches neither set, both
    sets, or whose marker claim is absent is ambiguous and denies.
  - When client-subject tokens are admitted, the issuer policy MUST record the
    non-collision posture: the issuer MUST guarantee that resource-owner and
    client-subject `(iss, sub)` coordinates are disjoint.
  - Absent, unknown, or ambiguous classification always denies; no fallback to
    the other class is attempted.
  - The access token MUST NOT carry `nostr_owner_pubkey`; its presence, with
    any value, denies.

OIDC ID tokens always deny, even when `iss`, `aud`, and `sub` match.  A
generic or absent `typ` has no accepted class.  `nip-fi-agent+jwt` is accepted
only under the dedicated NIP-FI class.  Failure under one class never triggers
validation under another.  [FI-TRACE-TOKEN-CLASS]

### Time bounds

**Required claims:** `iat` and `exp` MUST be present; absence denies.

**Policy knobs:** the relay enforces the following rules.  `maximum_assertion_age`
is a required positive finite configuration; a missing or non-positive
configuration denies.  `skew` is a non-negative finite maximum with default `0`;
it narrows acceptable bounds and cannot be omitted to mean "unchecked".

- `now < exp` — equality at expiry is expired
- `iat <= now + skew` — issuance is not in the future beyond allowable skew
- `now < iat + maximum_assertion_age` — caps total assertion age independent of `exp`
- `nbf <= now + skew` — when `nbf` is present (optional claim; absence is not an error)

[FI-TRACE-ASSERTION-VALIDATION]

### Assertion–key binding

The JWT claim `nostr_pubkey` MUST name the exact key the client proves via
NIP-42. The relay denies any token whose `nostr_pubkey` does not match
the NIP-42 `pubkey`.
[FI-TRACE-ASSERTION-KEY-MISMATCH]

This is the entire identity-to-key binding.  There is no relay-side binding
ledger; the assertion is the binding claim, and it is the assertion issuer's
responsibility to ensure the assertion names the correct key.

Community resolution MUST precede assertion verification.  The relay MUST resolve the
connection's `Host` to exactly one community, its expected audience, and its
configured issuer allowlist; an unknown or unresolvable host, or unavailable
community configuration, MUST fail closed with `authorization_unavailable`.
After bounded decoding looks up the exact issuer policy by `iss`, the relay MUST
immediately require that issuer to be authorized for the resolved community
before touching any issuer-specific dependency, including JWKS.  An untrusted
`iss` is used only to select or reject a candidate policy; it grants no
authority.  Signature verification remains mandatory before acceptance.
`VerifyAssertion` MUST compare `aud` with the resolved community's expected
audience; issuer policy selection by `iss` MUST NOT broaden either binding.

### Agent keys

An issuer MAY issue an agent assertion: an assertion whose `nostr_pubkey`
names an agent key acting for an owner key.  An agent assertion MUST use the
protected `typ` `nip-fi-agent+jwt` and MUST carry `nostr_owner_pubkey`: the
lowercase hexadecimal encoding of one 32-byte public key, distinct from
`nostr_pubkey`.  An issuer MUST NOT issue an assertion of any other type for a
key it has issued an agent assertion for, and MUST NOT issue an agent assertion
while the owner is not authorized by the issuer.

A relay MUST verify `nostr_owner_pubkey` as part of every `nip-fi-agent+jwt`
assertion.  An absent or malformed value, or one equal to `nostr_pubkey`, MUST
deny `evidence_rejected`.  A `nip-fi+jwt` assertion carrying
`nostr_owner_pubkey`, with any value, MUST deny `evidence_rejected`.  The relay
MUST record the value as the
owner of the session or request the assertion admits.  If the relay already
associates a different owner with the asserted key in the resolved community,
it MUST deny `authorization_denied`.
For every agent assertion, regardless of whether the asserted key is itself
authorized in the community, the relay MUST deny when the community bans the
asserted key or the owner, or when the issuer has denied either key.  Only
then, when the asserted key is not itself authorized in the community, the
relay MUST authorize it if and only if the issuer is trusted for the community
and the owner is authorized in the community when access is decided.

When the relay removes a key from a community's membership, it MUST, in the
same change, remove every member of that community, other than the community
owner, whose recorded owner is that key at the time of removal, and MUST close
the live sessions of the removed key and of every agent whose recorded owner is
that key.
[FI-TRACE-AGENT-OWNER]

### Unverified claims

Relays MUST ignore claims they do not verify.  An unverified claim — including
`sid`, `jti`, or issuer-private blocks such as `enterprise_identity` — grants no
authority and MUST NOT be logged or exposed in discovery or error responses.
Issuers SHOULD minimize claims in assertions visible to relays to reduce
unnecessary disclosure.

### Policy identity

```text
AssertionPolicyId = H(canonical assertion-policy contract)
TransportContractId = H(canonical transport contract)
```

`AssertionPolicyId` covers the canonical issuer, community issuer
association, audience, token class, allowed algorithms, key-source contract,
identity/key/claim mapping, time and size rules, and compiled verifier
behavior.  JWKS key rotation changes the snapshot, not the policy ID.
The key-source contract includes the JWKS transport. A mesh transport tag is
encoded only when `jwks_transport` is `mesh`; `public_https` is represented by
the absence of that tag.
`TransportContractId` covers the client-attached field, parsing, attachment,
and no-fallback semantics.

## Relay virtual issuer

A relay MAY support admission using a community-managed list of Nostr keys.
The virtual issuer authenticates a listed service as a Client and an attested
agent as an Agent. It requires no external identity service or JWKS.

### Community policy

The relay operator controls whether the virtual issuer is enabled in each
community. It is off by default. Each community controls one allowlist of
Nostr keys. Admission requires both operator enablement and a listed
principal in the resolved community. An empty list authorizes no principals.

A signed command to add or remove a key MUST be authorized by the signer's
roster role as owner or admin in the bound community. The relay MUST check
that role and the enabled state in the same transaction as the mutation.
Operator status alone grants no entry rights, and community roster roles
grant no right to change enablement. Disabled communities reject entry
changes. Reads of the list MUST be scoped to the bound community and
subject to its management authorization.
[FI-TRACE-VIRTUAL-AUTHORITY]

The relay MUST bind the request's Host to the serving community before
loading its enabled state and allowlist, including for dynamically
provisioned communities. The assertion audience is the community's exact
canonical HTTPS URI, `https://<normalized host>`. A community with only the
virtual issuer rejects Bearer evidence. An unavailable JWT resolver cannot
establish that a JWT binding is absent.
[FI-TRACE-VIRTUAL-COMMUNITY]

### Allowlist management

The operator submits a NIP-98 signed
`POST /operator/communities/nip-fi-allowlist` with a JSON body containing
`community_id`, `expected_host`, and the boolean `enabled`. The signed
request MUST bind the body. The operator can read the enabled state by
signing a `GET` to the same path with `community_id` and `expected_host`
query parameters. The relay MUST check operator authority and require
the named community to match the expected host for both operations.

Community owners and admins send a NIP-98 signed `POST /api/nip-fi/allowlist`
with the raw signed NIP-01 event as its JSON body. Kind `9037` adds an entry
and kind `9038` removes one. The NIP-98 proof MUST bind the exact body bytes
and use the command signer's key. Each command MUST have empty content and
exactly these two tags.

| Tag | Meaning |
|---|---|
| `["p", "<key hex>"]` | Target Nostr public key as 32 bytes of lowercase hexadecimal. |
| `["aud", "<community URI>"]` | Exact canonical HTTPS URI of the bound community. |

The relay MUST verify the event ID, signature, and freshness, and check the
audience against the bound community. It MUST consume the event ID atomically
with the authorized mutation so delivery of the same command cannot reapply
a stale change. The relay processes the command directly, outside the event
store.

A relay MAY bound the number of entries per community. A command adding a
new key to a full list MUST fail with `409` and error `allowlist_full`
without consuming its event ID. Adding a key already on the list and
removing a key are unaffected.

A community owner or admin can read the bound community's list with a
NIP-98 signed `GET /api/nip-fi/allowlist`, which returns an object with a
boolean `enabled` and a `keys` array of lowercase hex pubkeys.

When the community has a JWT issuer binding, both management operations
MUST also require a current JWT assertion paired with the NIP-98 signer.
A virtual assertion cannot authorize changes to its own trust list.
Only a community without a JWT binding can bootstrap with NIP-98 alone.

### Signed assertion

The assertion is an ephemeral NIP-01 event of kind `27236`. Its JSON object
MUST have exactly the seven NIP-01 member names (`id`, `pubkey`, `created_at`,
`kind`, `tags`, `content`, and `sig`), with no duplicates. Its `pubkey` is the
asserted key, `created_at` is its issuance time in positive Unix seconds
(`iat`), and `content` MUST be the empty string. The `id`, `pubkey`, and `sig`
use lowercase hex. The relay MUST verify the event ID and BIP-340 signature.
Only these tags are allowed, each with exactly the elements shown.

| Tag | Cardinality | Validation |
|---|---|---|
| `["aud", "<community URI>"]` | Exactly one | Exact byte match to the canonical URI of the Host-resolved community. |
| `["expiration", "<Unix seconds>"]` | Exactly one | Canonical positive decimal seconds, with no leading zeroes. The value is `exp` and MUST exceed `iat`. |
| `["auth", "<owner hex>", "<conditions>", "<signature hex>"]` | Zero or one | A [NIP-OA](NIP-OA.md) attestation from a key distinct from the asserted key. |

The relay MUST require `iat <= now + skew`, `now < iat + maximum_assertion_age`,
and `now < exp`. The default virtual issuer bounds are 60 seconds of future
skew and 300 seconds of maximum assertion age. Equality at expiry or the
maximum age denies. The assertion is ingress evidence and MUST NOT be
published, stored as a relay event, or used as a possession proof.

A delegated assertion MUST satisfy the NIP-OA signature and every signed
condition. The conditions MUST be at most 1,024 bytes and include at least
one `kind=27236` and one `created_at<T` clause. Every kind clause MUST name
`27236`. In addition to
checking each timestamp condition against `iat`, the relay MUST require
`now < T` for every such upper bound. The earliest `T` bounds live admission
and use, including acceptance of deferred actions. This check prevents a new
assertion with a backdated event timestamp from extending the owner's grant.

### Authorization after verification

When the feature is enabled, an assertion with no `auth` tag can admit
the signer as Client if the community allowlists that key. An assertion with
one valid `auth` tag can admit the signer as Agent if the community
allowlists the attesting owner.
The agent remains the actor and the relay records the owner separately.
Invalid or untrusted delegation evidence denies without trying Client
admission. [FI-TRACE-VIRTUAL-DELEGATION]

After possession-proof pairing, the relay MUST check the actor's recorded
owner in the resolved community. A key with a recorded owner MUST use an
Agent assertion from that owner. A Client assertion for such a key or an
Agent assertion naming a different owner denies `authorization_denied`.
Unavailable ownership state denies `authorization_unavailable`. An owner
attestation on a separate possession proof cannot substitute for the signed
assertion's owner attestation. A new owner link MUST end live Client
sessions for that key in that community.
[FI-TRACE-VIRTUAL-SELF] [FI-TRACE-VIRTUAL-DELEGATION]

The relay constructs `iss` as `urn:buzz:nip-fi:allowlist:<community URI>`
from the verified audience. For Client, `sub` is `client:<asserted key hex>`.
For Agent, `sub` is `agent:<owner key hex>:<asserted key hex>`. External JWT
issuer configuration MUST reject this reserved namespace. The verified
assertion carries no publishable profile and grants no issuer capabilities.

The relay MUST pair the verified asserted key with the independently proven
NIP-42 key on WebSocket (including audio) or the key from the accepted HTTP
possession proof. Both transports MUST use the same virtual issuer identity
and actor class for the same verified assertion. Virtual issuer admission
does not create community membership, enroll a key in a channel, or confer
operator privileges or person status. Existing membership rules, including
the rules for an agent with a verified owner, channel access checks, bans,
and owner consistency checks continue to apply.
[FI-TRACE-VIRTUAL-MEMBERSHIP]

### Trust removal

Removing an allowlisted key revokes Client admissions by that key and Agent
admissions delegated by it in that community. Disabling a community's
virtual issuer revokes all its effective grants and preserves its allowlist
entries. Admissions in unaffected communities or under other issuers keep
their own authority.

Removal and disablement take effect when the shared durable update commits.
A grant carries a generation that remains stable while the grant stays
effective. Re-adding a removed entry or re-enabling a community creates
fresh grant generations. New admissions can use these generations.

Every serving process MUST check authoritative grant state at admission
and enforce the captured generation at live use. Once removal or
disablement commits, the next HTTP request, WebSocket admission, or live
operation using the revoked grant MUST deny, even if the relay missed a
notification or restarted. A racing admission MUST be refused or caught
by termination.

On commit, the relay MUST reuse the local NIP-FI disconnect path for both
root and audio sockets. It uses the [issuer and key-or-owner match](#deny-scope)
with the community's virtual issuer and the removed key, and additionally
matches the revoked grant generation. The relay MUST notify peers of the
commit on a channel that every serving process hears in every mode, never a
shadow-only one. A disablement is one notification for the whole community:
grant generations increase across all communities, so it closes the
issuer's sessions at or below the highest retired generation. Peers MUST poll
shared state to cover missed notifications, and MUST rescan promptly after
reconnecting to the notification channel or falling behind it. Peer socket
closure may follow asynchronously. Generation matching preserves
sessions established under a fresh grant when a close arrives late.
[FI-TRACE-VIRTUAL-LIVE-TRUST]

Relays that support deferred actions MUST bind each accepted action to its
admitting community, virtual issuer, role, actor, verified owner if
present, and grant generation. Acceptance MUST require fresh evidence and a
matching generation, serialized with the shared removal update. Before
execution, the relay MUST check applicable permissions and require a matching
grant generation inside the execution transaction, serialized against removal.
A missing grant or a different generation fences the stored admission.
Fenced work MUST be cancelled and remains fenced across process restarts
and regrant. Unavailable policy or revocation state MUST prevent admission,
live use, and execution until the relay can verify that state.

A send accepted while the assertion and any NIP-OA delegation are fresh
may execute after their deadlines, including at equality, if it still
passes the execution checks. Reaching either deadline ends live authority
and the right to enqueue further work under that admission.
[FI-TRACE-VIRTUAL-DEFERRED-TRUST]

## Client-attached transport

The client sends exactly one `Nostr-Federated-Identity` field on the
WebSocket upgrade request or protected HTTP request, using one of the two
forms below. The case-sensitive scheme and value are separated by one space.

```text
Nostr-Federated-Identity: Bearer <compact-JWS>
Nostr-Federated-Identity: Nostr <base64-kind-27236-event>
```

`Bearer` selects JWT verification. `Nostr` selects virtual issuer verification
and carries the UTF-8 JSON event encoded with standard padded RFC 4648 base64.
The maximum decoded event size is 16,384 bytes. Shared parsing rules reject
repeated, comma-combined, empty, malformed, unknown-scheme, or mixed-profile
fields and whitespace within a value. The NIP-FI header is distinct from the
HTTP possession-proof header `Authorization`. Assertions MUST appear only in
the designated header, never in URLs, query parameters, published Nostr
events, tags, or filters. [FI-TRACE-TRANSPORT-CLOSED]

Server policy determines which profiles are authorized for the resolved
community. A supplied assertion cannot enable either profile. Verification
failure never falls back to the other profile or to proof of possession
alone on a protected surface. A missing field yields `missing_evidence`
where required. Invalid, disabled, or untrusted virtual issuer evidence
yields `evidence_rejected`.

## Verification

The relay verifies JWT assertions **offline** against configured per-issuer
JWKS snapshots. The [relay virtual issuer](#relay-virtual-issuer) uses local
policy. No IdP contact occurs at admission time.

### Community issuer authorization

Each configured community MUST declare an explicit allowlist of issuer URIs
that may authorize identities for that community.  An issuer policy selected by
exact `iss` matching is usable only when that issuer is present in the resolved
community's allowlist.  A global `IssuerRegistry` MAY hold the shared policy and
JWKS configuration, but it MUST NOT by itself authorize an issuer for every
community.  Deployments MUST reject a community configuration that has no
canonical host URI, has an ambiguous Host mapping, or grants an issuer access
without an explicit community association.

The community allowlist and its canonical audience are deployment policy, not
claims supplied by the requester.  The relay MUST resolve them before assertion
verification and MUST fail closed with `authorization_unavailable` when the
community configuration is missing or unavailable.

### Multi-issuer registry

The global `IssuerRegistry` remains
shared for issuer policy and JWKS lookup; community authorization is a separate
deployment mapping from canonical host URI to
`(expected_aud, authorized_issuers)`.  `VerifyAssertion` consumes the
Host-resolved mapping, so a globally known issuer is not implicitly trusted by
every community.

The `nostr_pubkey` claim is unconditionally required — absence rejects
regardless of issuer policy.

### JWKS snapshot

Each issuer policy configures:

- `jwks_uri`: selects the authenticated key source. With the default
  `public_https` transport, it MUST use HTTPS and contain no credentials or
  fragment. DNS address checks and pinning are specified under
  [Security considerations](#security-considerations).
- `jwks_transport`: optional per-issuer transport, defaulting to
  `public_https`. The explicit value `mesh` permits an HTTP URI only when it
  uses a DNS hostname rather than an IP literal and has no userinfo, query,
  fragment, or backslash. The only accepted IPv4 ranges are RFC 1918 (`10/8`,
  `172.16/12`, and `192.168/16`), CGNAT (`100.64/10`), reserved `240/4` except
  `255.255.255.255`, and loopback `127/8`. The only accepted IPv6 ranges or
  addresses are ULA (`fc00::/7`) and `::1`. Every other IPv4 or IPv6 class is
  rejected. IPv4-mapped, IPv4-compatible, NAT64, 6to4, and SIIT-translated
  IPv6 addresses are also rejected; embedded IPv4 does not inherit eligibility.
  Every DNS answer is checked and the first allowed address is pinned. Empty or
  mixed answers deny the fetch. Loopback is accepted for isolated local use;
  in production it can reach services on the relay host, so operators MUST
  constrain endpoint selection and egress accordingly. Mesh transport does not
  authenticate itself: selecting it is an operator assertion that the
  deployment enforces mutual TLS peer authentication and integrity protection,
  endpoint authorization, and egress restrictions. The relay cannot verify
  those properties. Unauthenticated HTTP permits JWKS key substitution and
  issuer impersonation. There is no public-network fallback.
- `refresh_interval_seconds`: positive, ≤ 1 year, strictly less than
  `key_snapshot_hard_deadline_seconds`.
- `key_snapshot_hard_deadline_seconds`: the outer time bound after which no
  assertion verified under this snapshot can authorize.

The snapshot is re-fetched periodically.  A key added to the JWKS is accepted
after the next fetch; a key removed from the JWKS causes any assertion verified
under that key to deny on next revalidation.  [FI-TRACE-JWKS-ADD]
[FI-TRACE-JWKS-REMOVE]

The snapshot is authenticated: no external consumer can relabel one issuer's
JWKS as another's.  The maximum number of keys per snapshot is bounded before
any attacker-controlled `kid` lookup.

### Verification procedure

```text
VerifyAssertion(token, community, D, R_t):
  // `community` is the immutable result of Host resolution by the caller;
  // it contains `expected_aud` and the authorized issuer URI allowlist.
  AssertCommunityConfig(community) or DENY(authorization_unavailable)

  // 1. Select issuer policy and authorize it for this community
  (header, claims) := BoundedJwsDecode(token) or DENY(evidence_rejected)
  policy := IssuerRegistry[claims.iss] or DENY(evidence_rejected)
  AssertIssuerAuthorized(policy.iss, community.authorized_issuers) or DENY(evidence_rejected)

  // 2. Validate token class, typ, and algorithm
  ValidateTokenClass(policy, header) or DENY(evidence_rejected)
  AssertAsymmetricAlgorithm(header.alg) or DENY(evidence_rejected)

  // 3. Validate signature against current authenticated JWKS
  snapshot := policy.key_source.get_snapshot() or DENY(authorization_unavailable)
  key := snapshot.find(header.kid) or DENY(evidence_rejected)
  VerifySignature(token, key) or DENY(evidence_rejected)

  // 4. Validate remaining claims against the resolved community and issuer policy
  AssertExactIss(claims.iss, policy.iss) or DENY(evidence_rejected)
  AssertAudienceMatch(claims.aud, community.expected_aud) or DENY(evidence_rejected)
  AssertTimeBounds(claims, policy) or DENY(evidence_rejected)  // [FI-TRACE-ASSERTION-VALIDATION]
  k_claimed := ParseHexKey(claims.nostr_pubkey) or DENY(evidence_rejected)
  owner := absent
  if header.typ == "nip-fi-agent+jwt":
    owner := ParseHexKey(claims.nostr_owner_pubkey) or DENY(evidence_rejected)
    AssertNotEqual(owner, k_claimed) or DENY(evidence_rejected)
  else:
    AssertAbsent(claims.nostr_owner_pubkey) or DENY(evidence_rejected)

  return VerifiedAssertion(identity=(claims.iss, claims.sub), asserted_key=k_claimed,
                           owner=owner,
                           authority_deadlines=ComputeDeadlines(claims, snapshot))
```

The verifier is **fail-closed**: any unreadable, missing, ambiguous, or
expired input denies.  A missing or unavailable JWKS snapshot or community
configuration denies with `authorization_unavailable`; all other failures deny
with `evidence_rejected`.
[FI-TRACE-DEPENDENCY-FAIL-CLOSED]

### Admission at connection

On WebSocket upgrade, steps 2 and 3 below describe JWT admission. For the
`Nostr` scheme, extract and verify the [signed assertion](#signed-assertion)
against the [community policy](#community-policy) for the resolved community.
Use steps 4–6 to prove and register the actor and owner, then check the
authoritative grant and record its generation in place of step 7's JWT
deny-set check. Admit only while live and uncancelled, as in step 8. The
[trust removal](#trust-removal) rules govern subsequent use.

1. Resolve the connection's `Host` to `community`, including its canonical
   `expected_aud` and configured issuer allowlist; unknown, ambiguous, or
   unavailable community resolution → deny `authorization_unavailable`.
2. Extract the compact JWS `token` from `Nostr-Federated-Identity`; missing or
   malformed → deny `missing_evidence` or `evidence_rejected`.
3. Call `VerifyAssertion(token, community, D, R_t)`; any error → deny per the
   rejection table.
4. Complete NIP-42 handshake; validate AUTH event, extract `k`.
5. Assert `verified.asserted_key == k`; mismatch → deny `authorization_denied`.
   [FI-TRACE-ASSERTION-KEY-MISMATCH]
6. Register the session's proven `k` and admitting issuer `iss` in the
   relay's session table, making it visible to the disconnect close scan.
   Registration includes the session's owner, if any.
   Registration MUST occur before the deny-set check in step 7.  This ordering
   ensures any connection that straddles a concurrent disconnect is caught by
   one side or the other: either the close scan sees the registered session, or
   the deny-set check (step 7) sees the inserted entry.  Both checks use the
   same keys: `(iss, k)` and, for a session with an owner,
   `(iss, verified.owner)`.  A concurrent disconnect close scan MAY cancel
   this registered connection before step 8; cancellation is terminal, so a
   cancelled connection MUST NOT be admitted.
7. Check the deny set for `(iss, k)` and, if `verified.owner` is present, for
   `(iss, verified.owner)`.  Either entry denies `authorization_denied` when
   it covers the assertion (see Deny scope); each key is checked
   independently and either denial wins.
   [FI-TRACE-DENY-SET]
8. Admit the connection only if it remains live and uncancelled.  The session's
   authority deadline is the minimum of all `authority_deadlines`; see Session
   policy.

## Session policy

### Maximum connection lifetime

Every NIP-FI deployment MUST configure a positive finite
`max_connection_lifetime_seconds`.  This is a **required deployment knob**;
there is no default that permits an indefinite session.  Operators MUST select
a value; infosec policy governs the specific bound.

A connected session MUST be terminated no later than `connection_time + max_connection_lifetime_seconds`,
regardless of assertion expiry.

The effective session deadline is:

```
session_deadline = min(
    connection_time + max_connection_lifetime_seconds,
    min(authority_deadlines),        // from VerifiedAssertion
    key_snapshot_hard_deadline       // for JWT assertions
)
```

For a virtual issuer, authority deadlines are `exp`,
`iat + maximum_assertion_age`, and the earliest NIP-OA upper bound if present.
Equality at any deadline is expired. Arithmetic is overflow-safe.
[FI-TRACE-LEASE-BOUND]

### Re-authentication

There is **no in-band session renewal**.  When a session expires, the relay
closes the WebSocket.  The client must open a new connection with a fresh
assertion on the upgrade request and complete a fresh NIP-42 proof.  A silent
re-mint riding an existing issuer/IdP session is an issuer implementation
detail; the relay never sees anything other than a new upgrade request.

### Reconnect after expiry

A client whose session expired due to normal TTL expiry may reconnect
immediately provided the issuer can supply a fresh assertion.  Session expiry
does not imply key revocation or identity loss; that is the issuer's domain.
Clients SHOULD proactively obtain a fresh assertion before expiry and reconnect
with it.  Nothing in this section forbids early re-exchange; renewal remains
out of band rather than an in-band session operation.

## Admin disconnect API

An external JWT issuer can terminate live relay sessions for a specific
public key via an authenticated `disconnect` call. The virtual issuer uses
[community entry removal or operator disablement](#trust-removal).

### Semantics (deny-until-TTL)

A disconnect call causes the relay to:

1. Insert a **deny entry** keyed by `(iss, target_pubkey)` into the relay's
   in-memory deny set, with an absolute expiry of `until` (a Unix timestamp
   carried in the signed command JWT; see Command JWT) and the command's scope
   (see Deny scope).  If an entry for `(iss, target_pubkey)` already exists, the relay
   MUST merge them under the Deny scope merge rule — an accepted disconnect
   MUST NOT shorten an active deny.  A past-`until` command still performs its
   scoped close but MUST NOT clear, shorten or strengthen an independently
   active entry.  Any subsequent connection or admission attempt for that
   pubkey under the same issuer whose assertion the entry covers is denied
   `authorization_denied` until `now >= until`.  If the deny set is at
   capacity and a new entry cannot be inserted, the relay MUST reject the command
   `503`; no sessions are closed and no replay state is consumed.
2. Close all live WebSocket connections registered under the command's issuer
   whose proven `k` equals the target pubkey or whose recorded owner equals
   the target pubkey, whether or not admission has completed, synchronously,
   limited to the close scope (see Deny scope).
   Disconnect cancellation is terminal: a cancelled in-progress connection
   MUST NOT be subsequently admitted.  Connections
   registered under another issuer are not affected.

### Deny scope

A command MAY carry `revoke_through` (C).  Without C, its deny entry covers
the whole key.  With C, it covers only assertions whose verified signed `iat`
is at or before C.

- **Admission.** An entry `(iss, key, until, C?)` denies an otherwise-valid
  assertion exactly when `now < until` and either C is absent or the
  assertion's verified signed `iat <= C`.  The `iat` is the verified claim,
  never optional profile evidence.  This holds for WebSocket and HTTP
  admission, for `(iss, k)` and `(iss, verified.owner)` alike.  Every other
  authorization check still applies.
- **Close scope.** A command with C closes only matching sessions whose
  admitting assertion's verified `iat <= C`, including in-progress ones; a
  command without C closes all matching sessions.  The close scope is the
  union of the command's scope and the scope of any active entry for the
  same key after merging, so a stronger active denial also applies.  A
  session registers its verified `iat` before the post-registration deny
  check, so a session straddling a disconnect is caught by the close scan or
  the deny check.  A past-`until` command still performs its scoped close but
  MUST NOT create, shorten or strengthen an active entry.
- **Comparison.** `iat <= C` compares the full verified instant, including
  any fractional part, against the integral C.
- **Merging.** Merging an incoming entry into an active one takes the later
  `until`; a whole-key scope beats a cutoff; two cutoffs merge to the larger
  C.  An expired entry contributes nothing: an active entry ignores an
  expired incoming one, and an incoming entry replaces an expired one.
  Activity is judged at the instant the merge is applied.  These rules hold
  identically for local state, any shared or durable store, inter-process
  propagation and restore.
- **Records.** A stored or propagated entry without C means whole-key.
  Unreadable revocation state MUST NOT be treated as allowed.
- **Issuer duty.** An issuer that sends C MUST ensure that every still-valid
  assertion it released under the revoked authority has `iat <= C`.  While
  a cutoff is active, it MUST NOT release a recovery assertion for that key
  whose `iat <= C`.  It MUST record the revocation, C and the queued
  delivery atomically, and retries MUST resend the recorded policy rather
  than a new one.

Oracle: with an active entry `(iss, k, until, C)`, an assertion for `k`
signed with `iat = C` is denied and closed by every disconnect for `k`, an
assertion signed with `iat = C + 0.5` is admitted and survives every
redelivery of that command, and a whole-key entry for its owner still denies
it.  [FI-TRACE-DENY-SET]

The relay holds the deny set in memory and MAY also keep it in shared storage
that outlives a relay process, with each entry expiring at its `until`.  A
relay that keeps such storage MUST record an accepted command there before
reporting success, and MUST NOT admit protected connections or protected HTTP requests after a restart
until it has restored the active entries.  A relay without such storage MAY
forget active deny entries on restart.  In that case, if the issuer stops
issuing assertions and re-push completes before any expired-entry reconnection
attempt, the residual exposure after a restart is bounded by
`max(0, min(exp, iat + maximum_assertion_age) - now)`.  If the issuer continues
issuing or re-push does not complete in time, that formula does not apply and
access may continue beyond it.  Neither mode covers loss of the shared storage
itself.  [FI-TRACE-DENY-SET]

The relay MUST bound the deny set size **per issuer**.  Capacity exhaustion under
one issuer MUST NOT cause rejection of another issuer's commands; the `503`
capacity check is evaluated against the command's own issuer bound.
Implementations MUST evict only expired entries; when an issuer's partition is
at capacity and all entries are still active, the relay MUST reject the new
command `503` without removing any existing entry.

The `until` timestamp MUST NOT exceed the maximum possible remaining assertion
validity for any assertion the issuer could currently mint.  Because an
assertion accepted at the future-skew boundary (`iat <= now + skew`) remains
valid until `iat + maximum_assertion_age`, the latest possible authority deadline
is `now + skew + maximum_assertion_age`; the relay MUST enforce
`until <= now + skew + maximum_assertion_age` for this issuer policy.  An
`until` that exceeds this ceiling is rejected `400`.  Supplying an
`until` in the past is a no-op disconnect (sessions are still closed, deny entry
is immediately expired); this is not an error.

The deny entry is keyed `(iss, target_pubkey)` and applies to admission
across **all communities** served by the relay under that issuer.
Key-level revocation is intentionally not community-partial: a key revoked
by its issuer loses access in every community that issuer governs.

In a deployment with multiple relay processes, the deployment MUST propagate
both the session-close and the deny entry to every process serving admissions
for the issuer's communities.  The propagation mechanism is deployment-defined
(for example, the existing inter-process message bus — the same posture as JWKS
snapshot convergence); each process holds its own RAM copy.  Propagation is
asynchronous with no protocol-level completion bound.  The issuer re-push duty
specified below is the recovery path for lost propagation, exactly as for relay
restart.  A success response from the receiving process does not imply
cluster-wide application.

### Deferred actions

A **deferred action** is something a relay accepts from an admitted session or
request and carries out later, when the acting key may have no session at all.
A pending send (NIP-SL) is one.  Closing sessions and denying admission do not
stop it.  So a relay that supports deferred actions records each disconnect in
durable storage shared across its processes, and deferred-action executors
enforce those disconnect records.  Live disconnect handling stays independent
of every deferred-action feature.

With each deferred action it accepts, the relay MUST store the issuer, the
owner, if any, the verified `iat`, and the storage-clock admission instant of
the admission that carried it, so deferred-action acceptance, background
cancellation, and execution can check whether any disconnect record fences it.

A **disconnect record** holds a command's `iss`, `target_pubkey`, `until` and
scope (see Deny scope), and `recorded_at`, the time the relay wrote it.  The
record **fences** an admission when all of these hold:

- The record's issuer made the admission.
- The admission's proven key or recorded owner is the record's target pubkey.
- The record's scope covers the admitting assertion.
- The admission happened at or before `recorded_at`, or before `until`.
  The relay MUST determine every admission's time and `recorded_at` on one
  clock, that of the durable storage, so that wall-clock skew between processes
  cannot leave an admission unfenced.  The stored admission time MUST NOT be
  later, on the storage clock, than the deny-set check for that admission (for
  example, by reading the storage clock directly or projecting a local
  monotonic instant captured no later than the deny-set check with a
  conservative early drift margin).  The connection's lifetime is counted from
  the admission instant.

When a disconnect command passes step 7 of `VerifyCommandJwt`, the durable
disconnect store has already recorded the command's disconnect record atomically
with the replay claim (including past-`until` disconnects, which write an
immutable historical record without touching any active login deny entry or
active deny-set cap), and the relay closes live sessions and propagates the deny
entry immediately before answering `200`.  If committing the disconnect record
fails or would exceed the per-issuer active or retained record bound, the relay
MUST reject the command `503` without consuming `jti` (on capacity exhaustion)
or closing sessions.  An issuer that gets an unknown-outcome `503`, or no
answer, retries with a freshly signed command (new `jti`), because the `jti`
and disconnect record may already have committed.  The retry writes its own
record with its own `recorded_at`.  A command has taken full effect for
deferred actions only when the relay answers `200`.

The relay MUST bound the disconnect records it keeps per issuer, independently
of the active deny-set bound and of other issuers.  With a maximum connection
lifetime `L`, it MUST keep a record until at least `max(recorded_at, until) + L`
(plus any drift cushion), and after that MUST continue keeping the record for as
long as any pending deferred action it fences still exists, unless another kept
record fences every admission this one fences and stays retained at least as
long.

Enforcement belongs to each deferred-action feature:

1. On acceptance, the relay MUST check durable disconnect records against the
   admission and refuse any fenced admission with `authorization_denied`.  If
   the instruction targets an existing pending deferred action whose stored
   admission is already fenced, the relay MUST cancel that action and refuse
   the replacement rather than restoring or overwriting it.
2. Before executing a deferred action, the executor MUST re-check durable
   disconnect records inside the execution transaction against the stored
   admission metadata, serialized against disconnect recording so that a fenced
   action never commits after the disconnect command answers `200`, and cancel
   any fenced action instead of executing it.  Because admission time and
   `recorded_at` share one storage clock and disconnect records remain retained
   until `max(recorded_at, until) + L` (plus drift) and while any fenced
   pending action exists, an acceptance that races a disconnect either fails at
   acceptance or is cancelled before execution and never commits after `200`.
3. A relay SHOULD asynchronously sweep pending deferred actions against durable
   disconnect records so cancellations and user-visible statuses surface
   promptly before execution time.

A relay MUST NOT accept deferred actions while any process answering disconnect
commands for the same storage does not record disconnects as specified by this
section.  Processes that do not enforce this section MUST NOT run against
storage holding pending deferred actions.

A cancelled deferred action stays cancelled: a later assertion for the same key
does not restore it.  [FI-TRACE-DEFERRED-ACTIONS]

### Transport

The disconnect endpoint is an authenticated issuer→relay API, not a public
Nostr protocol.

### Command JWT

Authentication uses a short-lived signed command JWT with a dedicated token
type.  The relay verifies it with a **dedicated command verifier** that reuses
the same `IssuerRegistry`, bounded JWS parsing, issuer-bound JWKS snapshots,
signature verification, audience, and time-bound primitives as assertion
verification, but operates over a distinct token type and produces a closed
command result.  The `VerifyAssertion` primitive is not used here.

The command JWT protected header MUST carry `"typ": "nip-fi-command+jwt"`.
Any other `typ` value denies before claim parsing.

The command JWT MUST carry the following claims:

| Claim | Requirement |
|---|---|
| `iss` | Exact issuer URI matching an authorized issuer in the registry. |
| `sub` | Issuer principal identifier.  The relay checks this is an authorized issuer principal. |
| `aud` | Audience matching the relay's configured audience value for this issuer. |
| `iat` | Issuance time.  MUST satisfy `iat <= now + skew`. |
| `exp` | Expiry time.  MUST be finite; relay enforces `now < exp`. |
| `jti` | Unique, non-guessable identifier for this command.  Used for replay prevention; see below. |
| `method` | Exactly `"POST"` (uppercase literal).  Binds the command to the HTTP method. |
| `path` | Exactly `"/api/nip-fi/disconnect"` (literal string).  Binds the command to the endpoint. |
| `cmd` | Exactly `"disconnect"` (literal string).  Operation selector. |
| `target_pubkey` | Lowercase hexadecimal encoding of the target 32-byte Nostr public key — the same encoding required for the assertion `nostr_pubkey` claim. |
| `until` | Unix timestamp (NumericDate) at which the deny entry expires.  MUST NOT exceed `now + skew + maximum_assertion_age` for this issuer policy.  The relay validates this ceiling; a value that exceeds it rejects `400`. |
| `revoke_through` | OPTIONAL.  Integral NumericDate C limiting the deny to assertions with `iat <= C` (see Deny scope).  Absent means the whole key.  A present value that is `null`, nonnumeric, fractional or unrepresentable rejects `evidence_rejected` before any state changes. |

The `maximum_command_age` policy knob is a required positive finite
configuration per authorized issuer, with a normative upper bound of
60 seconds.  The relay enforces `0 < maximum_command_age <= 60` and
`now < iat + maximum_command_age` in addition to `now < exp`.  A missing,
non-positive, or out-of-range configuration denies.

The `VerifyCommandJwt` procedure:

```text
VerifyCommandJwt(token, request_method, request_path, request_body_pubkey):
  // 1. Bounded decode and type check
  (header, claims) := BoundedJwsDecode(token) or DENY(evidence_rejected)
  assert header.typ == "nip-fi-command+jwt" or DENY(evidence_rejected)

  // 2. Select issuer policy; verify signature
  policy := IssuerRegistry[claims.iss] or DENY(evidence_rejected)
  AssertAsymmetricAlgorithm(header.alg) or DENY(evidence_rejected)
  snapshot := policy.key_source.get_snapshot() or DENY(authorization_unavailable)
  key := snapshot.find(header.kid) or DENY(evidence_rejected)
  VerifySignature(token, key) or DENY(evidence_rejected)

  // 3. Validate claims (pure verification — no side effects)
  AssertExactIss(claims.iss, policy.iss) or DENY(evidence_rejected)
  AssertAudienceMatch(claims.aud, policy.aud) or DENY(evidence_rejected)
  AssertCommandTimeBounds(claims, policy) or DENY(evidence_rejected)
      // enforces: now < exp, iat <= now + skew, now < iat + maximum_command_age
  assert claims.method == request_method or DENY(evidence_rejected)
  assert claims.path   == request_path   or DENY(evidence_rejected)
  assert claims.cmd    == "disconnect"   or DENY(evidence_rejected)
  target_k := ParseHexKey(claims.target_pubkey) or DENY(evidence_rejected)
  until := claims.until or DENY(evidence_rejected)
  // Optional cutoff: absent → whole key.  Present but null, nonnumeric,
  // fractional or unrepresentable → deny before any state changes.
  if "revoke_through" in claims:
      assert IsIntegralRepresentableNumericDate(claims.revoke_through)
          or DENY(evidence_rejected)
      scope := IssuedThrough(claims.revoke_through)
  else:
      scope := WholeKey

  // 4. Validate until ceiling
  deny_ceiling := now + policy.skew + policy.maximum_assertion_age
  assert until <= deny_ceiling or REJECT(400)  // out-of-range until, not an auth failure

  // 5. Principal authorization (pure check — no side effects)
  AssertAuthorizedIssuerPrincipal(claims.iss, claims.sub) or DENY(authorization_denied)

  // 6. Signed-target / request-body agreement (pure check — no side effects)
  // The body carries the target pubkey so the relay can route the disconnect
  // without parsing the JWS first; the signed claim MUST agree with this
  // independently parsed input.  `until` has no such external routing role —
  // the signed claim is the sole authority and is not repeated in the body.
  assert target_k == request_body_pubkey or DENY(authorization_denied)

  // 7. Atomically reserve jti and insert deny entry — single all-or-nothing
  // admission mutation, after all pure authorization checks and before any
  // session close.  Combining both mutations here ensures a capacity failure
  // leaves neither behind: the jti is not burned, and the caller may safely
  // retry the same signed command.  Performing the jti reservation alone
  // (without the deny-entry insertion) would burn the command identity on a
  // capacity failure, making the 503 contract unimplementable.  Capacity
  // is checked against the per-issuer bound for claims.iss; a different
  // issuer's capacity exhaustion does not produce a 503 here.
  // On same-key collision: merge under the Deny scope merge rule, judging
  // activity at the moment of this mutation — never shorten an active deny.
  // A past-until command leaves any active entry unchanged; a fresh entry
  // with a past-until inserts an already-expired value (immediately inactive
  // for future admissions).
  effective_expiry := min(claims.exp, claims.iat + policy.maximum_command_age)
  AtomicReserveJtiAndDenyEntry(
      iss=claims.iss, jti=claims.jti, effective_expiry=effective_expiry,
      target_pubkey=target_k, until=until, scope=scope
  ) or DENY(authorization_denied)  // replay: jti already reserved
    or REJECT(503)                 // capacity: deny set full; neither mutation applied
    or REJECT(authorization_unavailable) // shared storage outcome unknown: jti and deny entry may be recorded; no sessions closed

  return CommandResult(target_pubkey=target_k, caller=(claims.iss, claims.sub),
                       until=until, scope=scope)
```

Any failure during `VerifyCommandJwt` is fail-closed: no sessions are closed
and the relay returns the appropriate error. Step 7 atomically records the
`(iss, jti)` replay claim together with the durable disconnect record in shared
storage before closing any sessions, so a `503` at step 7 closes nothing (see
Deferred actions). Only an unknown shared-storage outcome (described below) can
leave disconnect state behind without closing sessions.

### Request

```text
POST /api/nip-fi/disconnect HTTP/1.1
Nostr-Federated-Identity: Bearer <compact-command-JWS>
Content-Type: application/json

{"pubkey": "<lowercase-hex-32-byte-pubkey>"}
```

The relay calls `VerifyCommandJwt` passing the request method, path, and
body `pubkey` field; any failure denies per the rejection table.  `VerifyCommandJwt`
performs all pure authorization checks and then, as its single atomic admission
mutation (step 7), simultaneously reserves the `(iss, jti)` replay identity and
inserts the deny entry — both or neither.  A capacity failure at that step rejects
`503`; neither the jti nor the deny entry is recorded, and the caller may safely
retry the same signed command.  A relay that keeps the deny set in shared storage and cannot learn whether its write applied MUST reject `503` `authorization_unavailable` and close no sessions. The `jti` and deny entry may already be recorded, so the caller retries with a freshly signed command (new `jti`), not the same one.
After step 7 succeeds (having already persisted the durable disconnect record
required by "Deferred actions"), the relay MUST close every live connection
registered under the command's issuer (`claims.iss`) whose proven key equals
`CommandResult.target_pubkey` or whose recorded owner equals
`CommandResult.target_pubkey`, and whose admitting assertion falls in the
close scope (see Deny scope), whether or not admission has completed.
Disconnect cancellation is terminal: a cancelled in-progress connection MUST NOT
be subsequently admitted.  This close scan matches the deny
entry's `target_pubkey` against each connection's proven key and recorded
owner; connections registered under
another issuer are not affected.  The `until` expiry is taken exclusively from
the signed command JWT claim; the request body carries no `until` field.  An
unknown or unprovable pubkey is not an error; the relay responds `200`
with `{"disconnected": true}`.  An `until` value in the past is not an error;
sessions in the close scope are closed.  Absent an active same-key deny entry the past-`until`
creates no future denial; if an active entry already exists it remains unchanged
under the merge rule.

### Response

| Condition | Status | Body |
|---|---|---|
| Authorized; action taken or no-op | `200` | `{"disconnected": true}` |
| Missing or invalid command JWT | `401` / `403` | Per the rejection table |
| Malformed request body or `until` exceeds ceiling | `400` | `bad request\n` |
| Deny set at capacity | `503` | `deny set full\n` |
| Shared deny storage outcome unknown | `503` | `authorization unavailable\n` |
| Disconnect record not committed or at capacity (Deferred actions) | `503` | `disconnect not recorded\n` |

## HTTP ingress

In enforce mode, every protected HTTP request MUST carry both a NIP-98
authorization event and a NIP-FI assertion bound to the same key, and the
deployment verifies both.  NIP-98 proves key possession; NIP-FI proves
identity.  Without the assertion check, a principal holding an active key
can mint fresh NIP-98 events indefinitely and retain HTTP access for as long
as the key remains accepted — the assertion's TTL provides no bound because
the assertion is never examined.  Pairing introduces the assertion lifetime
bound; an active deny-set entry blocks the next request immediately.

### Protected surfaces

A **protected HTTP surface** is a deployment-configured set of routes for
which the deployment enforces NIP-FI admission.  In enforce mode, the
deployment MUST apply NIP-FI verification to all routes in the protected
set; unprotected routes outside the set are not governed by this spec.  The
protected set MUST be configured fail-closed: a route that cannot be
classified as exempt MUST be treated as protected.  Deployment operators
define the set; this spec assigns no normative route names.

The NIP-FI issuer→relay administrative API (e.g. `/api/nip-fi/disconnect`)
is **not** a protected HTTP surface.  It is a distinct administrative
transport governed exclusively by the command-JWT contract in Admin
disconnect API.  It carries `Nostr-Federated-Identity` for its command JWS,
not for an identity assertion, and MUST NOT be subjected to the HTTP ingress
admission procedure.

Only `GET` and `POST /api/nip-fi/allowlist` use the separate
[community management authorization](#allowlist-management). This lets the
community add its first key in enforce mode with an empty list. The
management authorization carries no authority to publish ordinary events
or open an authenticated session.

> **Non-normative examples of surfaces that may appear in a protected set:**
> HTTP API bridge, invite redemption, media storage, git smart-HTTP.

### Git smart-HTTP NIP-98 payload exemption

Relays accepting per-request Git proofs advertise `buzz-git-exact-proof` in
the NIP-11 `supported_extensions` array. This signals support for exact proofs
regardless of whether the relay also accepts legacy repository-root proofs.
A client supporting both forms checks the advertisement before signing
and chooses one form per Git operation. If the entry is present, the client
uses exact proofs. If the entry is absent or discovery fails, the client
uses repository-root proofs. A failed lookup is retried on the next operation.
A refusal MUST NOT trigger a retry with weaker evidence. The relay's own
policy always determines which forms it accepts.

Git smart-HTTP requests carry a standard NIP-98 event bound to the exact
request. Its `u` tag MUST be the exact endpoint URL, and its `method` tag MUST
be the real HTTP method. Each service has exactly two forms:

| Request | `method` | `u` |
|---|---|---|
| Ref discovery | `GET` | `{origin}/git/{owner}/{repo}/info/refs?service={svc}` |
| Pack RPC | `POST` | `{origin}/git/{owner}/{repo}/{svc}` |

`{svc}` is `git-upload-pack` or `git-receive-pack`. Discovery carries exactly
one query parameter, `service`. The RPC form carries no query. `{origin}` is
formed from the request authority identifying the tenant and the public HTTP
scheme. A relay behind TLS termination may derive the scheme from its configured
relay URL, but MUST NOT substitute the configured host for the request authority. `{repo}` is compared as requested, including any `.git`
suffix. Discovery binds the service in the query and RPC binds it in the path,
so a proof for one service, one repository, or one tenant is not accepted for
another.

The only exemption is the `payload` tag on the two pack RPC `POST` endpoints.
Pack bodies stream and can be very large, so the signer cannot hash the body
before the request starts. A `payload` tag MAY be present but is not required
there. Method binding and endpoint-URL binding are not exempt on any Git
endpoint.

In enforce mode, every Git request MUST carry a verified NIP-FI assertion
for the request's tenant and prove possession of the asserted key with
NIP-98. The relay MUST check the admitting issuer's revocation state on
each request. These checks apply equally to external and virtual issuers.
Allowlisting a key does not replace the request proof or extend repository
access. A prior request cannot satisfy these checks, even when a legacy
client reuses an event. An offboarded key is denied on its next request.

The following controls are REQUIRED:

1. NIP-FI assertion verification MUST run on every request.
2. The NIP-98 signature, `u`, `method` and timestamp MUST be verified on every
   request.
3. The proof timestamp MUST remain within a `±120s` window.
   Clients MUST sign a fresh exact proof for each request, including retries.
   Relays MUST reject repeated exact proof event IDs within the tenant for
   the proof's validity window, including when legacy root proofs are enabled.
4. Production deployments MUST use TLS.
5. Git endpoint routing MUST separate clone endpoints from push endpoints.
6. Every push MUST pass pre-receive hook push authorization.
7. Proof verification grants no authority by itself. After proofs pass, the
   deployment's repository authorization decides the request.

#### Legacy repository-root proofs

Older credential helpers sign one `GET` event for the repository-root URL
(`{origin}/git/{owner}/{repo}`) and reuse it for all three endpoints. A
deployment MAY accept such a proof in enforce mode for a migration period
through an explicit compatibility setting. While that setting is on, the
NIP-98 binding for those requests is repo-scoped, not endpoint-scoped or
service-scoped. Requests carrying a proof bound to an exact endpoint are still
checked against that endpoint. When the setting is off, enforce mode MUST
reject a repository-root proof on every Git endpoint. The NIP-FI, pairing,
issuer-specific revocation and timestamp requirements apply in both settings.

The endpoint-binding guarantee therefore holds for every enforce request only
with the compatibility setting off. A signer that never issues repository-root
proofs keeps its own endpoint and service scope in either setting.

This exemption applies solely to Git smart-HTTP. It is not a precedent for any
other surface.

### Media possession-proof exception (Blossom, kind 24242)

Kind `24242` Blossom auth events are accepted as the NIP-FI pairing possession
proof for media routes **only**.  This is a media-only, operation-specific
alternative possession format — not a general "signed Nostr event" escape hatch
and not precedent for any other surface.  Any future alternative proof format
requires an explicit axis-by-axis security review covering: payload/resource
binding, method/operation scope, audience/tenant scope, freshness, signature/key
pairing, transport cardinality, and cross-endpoint replay.

#### Scope fence

Kind-24242 proofs are valid **only** on the following routes and operations:

| Proof type (`t` tag) | Valid route | Method |
|---|---|---|
| `upload` | `PUT /upload`, `PUT /media/upload` | PUT |
| `get` | `GET /media/{hash…}`, `HEAD /media/{hash…}` | GET, HEAD |

No other protected route may accept a kind-24242 proof.  A kind-24242 event
presented on any other route MUST be rejected as `evidence_rejected`.

#### Upload proofs

Upload proofs MUST carry exactly one `x` tag whose value is the lowercase
hexadecimal SHA-256 of the exact consumed request body bytes.  The signed `x`
MUST be verified against the completed body; temporal admission is checked
before the body is consumed.

Upload proofs MUST carry exactly one `server` tag whose value matches the
request's already-resolved tenant host.  An upload proof with an absent or
mismatched `server` tag MUST be rejected as `evidence_rejected`.

#### Read proofs

Read proofs MAY be host-wide: no `x` tag is required for reads, and a valid
read proof authorizes reads of any blob on the one bound tenant host.

Read proofs MUST carry exactly one `server` tag whose value matches the
request's already-resolved tenant host.  A read proof with an absent or
mismatched `server` tag MUST be rejected as `evidence_rejected`.

If an `x` tag is present on a read proof: there MUST be exactly one, and it
MUST match the requested parent blob hash.  A mismatched `x` tag MUST be
rejected as `evidence_rejected`.

> **Named residual:** while a proof's `created_at` is within 120 seconds of
> the server's clock in either direction, and less than 120 seconds past its
> `expiration`, a captured full header set allows
> reading any media blob on exactly one tenant host.  This access is read-only,
> membership-checked, and revocable via assertion expiry or deny-map
> enforcement.  It is not state-changing and does not cross tenant boundaries.

#### Freshness

The following freshness rules apply to all kind-24242 proofs (upload and read):

- `created_at <= now + 120s` — bounded future skew; a proof dated more than
  120 seconds in the future MUST be rejected as `evidence_rejected`.
- `now - created_at <= 120s` — a proof older than 120 seconds MUST be rejected
  as `evidence_rejected`.
- Exactly one `expiration` tag MUST be present, MUST be valid
  (`expiration > now - 120s` at admission time), and MUST satisfy
  `expiration <= created_at + 60s`.
  An absent, duplicate, expired, or out-of-range `expiration` tag MUST be
  rejected as `evidence_rejected`.

#### Transport and cardinality

The following cardinality rules apply to all kind-24242 proofs:

- A missing `Authorization` header field MUST be treated as `missing_evidence`.
  Repeated, comma-combined, empty, malformed, or wrong-scheme `Authorization`
  values MUST be rejected as `evidence_rejected`.
- Exactly one `t` tag MUST be present.  A missing, duplicate, or unrecognized
  `t` value MUST be rejected as `evidence_rejected`.
- Exactly one `expiration` tag MUST be present (see Freshness above).
- Exactly one `server` tag MUST be present on all kind-24242 proofs (see
  Upload proofs and Read proofs above).
- If `x` is present, exactly one instance is permitted (see Upload proofs and
  Read proofs above).
- Malformed, empty, duplicate, or conflicting instances of any of these fields
  MUST be rejected as `evidence_rejected`.

#### Per-request pairing

Every kind-24242 proof MUST pass full assertion verification, exact key
equality between the asserted key and the kind-24242 event's public key, and
the issuer's per-request revocation check (see Admission procedure).

### Request format

Each protected HTTP request MUST present both of the following:

```text
Authorization: Nostr <base64-NIP-98-event>
Nostr-Federated-Identity: Bearer <compact-JWS>
```

`Authorization` carries the NIP-98 authorization event as specified in NIP-98.
The field MUST be present exactly once, MUST use the `Nostr` scheme with a
single base64-encoded event value, and MUST NOT be repeated, comma-combined,
empty, use an alternative scheme, or carry a fallback credential.  Missing,
repeated, comma-combined, empty, malformed, non-`Nostr`, or wrong-scheme
`Authorization` values deny.

`Nostr-Federated-Identity` uses the same [client-attached transport](#client-attached-transport)
as WebSocket. A virtual issuer request substitutes the `Nostr` assertion
format in that field and still sends its separate HTTP possession proof in
`Authorization`. Missing either field denies on a protected HTTP request.
[FI-TRACE-TRANSPORT-CLOSED]

### Admission procedure

On each protected HTTP request, steps 2 and 3 below describe JWT admission.
For the `Nostr` scheme, extract and verify the [signed assertion](#signed-assertion)
against the resolved community's [community policy](#community-policy).
Use steps 4 and 5 to prove possession and pair the actor, then check the
authoritative grant in place of step 6's JWT deny-set check before admission.
The [trust removal](#trust-removal) rules apply on every request.

1. Resolve the connection's `Host` to `community`, including its canonical
   `expected_aud` and configured issuer allowlist; unknown, ambiguous, or
   unavailable community resolution → deny `authorization_unavailable`.
2. Extract the compact JWS `token` from `Nostr-Federated-Identity`; missing or
   malformed → deny `missing_evidence` or `evidence_rejected`.
3. Call `VerifyAssertion(token, community, D, R_t)`; any error → deny per the
   rejection table.
4. Validate the NIP-98 `Authorization` event per NIP-98; extract the proven
   pubkey `k` from the event.  An absent, malformed, or invalid NIP-98 event
   → deny `missing_evidence` or `evidence_rejected` as appropriate.
   For requests with an authorization-relevant body, the NIP-98 event MUST
   contain exactly one `payload` tag whose value is the lowercase hexadecimal
   SHA-256 hash of the exact consumed request body bytes.  An absent,
   duplicate, or mismatched `payload` tag on such a request → deny
   `evidence_rejected`.  [FI-TRACE-HTTP-INGRESS]
5. Assert `verified.asserted_key == k`; mismatch → deny `authorization_denied`.
   [FI-TRACE-ASSERTION-KEY-MISMATCH]
6. Check the deny set for `(iss, k)` and, if `verified.owner` is present, for
   `(iss, verified.owner)`.  Either entry denies `authorization_denied` when
   it covers the assertion (see Deny scope); each key is checked
   independently and either denial wins.
   [FI-TRACE-DENY-SET]
7. Admit the request.

A body is **authorization-relevant** whenever any body byte influences the
authorization decision, target resource, requested capability, effect
selector, or state change.  Every state-changing body is authorization-relevant.
A body may be classified non-authorization-relevant only if none of those
properties derive from body fields that are not otherwise bound.  The
classification MUST be fail-closed: a body that cannot be classified as
non-authorization-relevant MUST be treated as authorization-relevant and a
`payload` tag required.

### Per-request verification

HTTP is sessionless.  **Every** protected request re-executes the full
admission procedure above; there is no session lifetime, no cached admission
decision, and no carry-over from a prior request.  The cumulative residual
bound `max(0, min(exp, iat + maximum_assertion_age) - now)` applies per
request — there is no per-connection lifetime partition to shorten it
further.  Issuers SHOULD configure short assertion TTLs consistent with the
deployment's acceptable revocation latency.

### Denial responses

Denial on a protected HTTP request produces an HTTP response (not a Nostr
text frame).  The same public denial classes, status codes, and fixed body
bytes from the Rejection and privacy table apply.  The response contains no
free text, reason code, issuer, subject, key, claim, or timing hint.
[FI-TRACE-DENIAL-ORACLE]

## Rejection and privacy

Public class is a function only of evidence the requester supplied, never of
private per-principal server state; `authorization_unavailable` is the sole
exception and reveals only that a required dependency or community/Host mapping
is unavailable.

| Private condition | Public class | Nostr text | HTTP response |
|---|---|---|---|
| assertion or proof absent | `missing_evidence` | `auth-required: authentication required` | `401`; `WWW-Authenticate: Nostr`; `Content-Type: text/plain; charset=utf-8`; body `authentication required\n` |
| unknown or community-unauthorized issuer; malformed, invalid, or expired evidence | `evidence_rejected` | `restricted: evidence rejected` | `403`; `Content-Type: text/plain; charset=utf-8`; body `evidence rejected\n` |
| assertion–key mismatch; disagreement with recorded agent ownership; revoked virtual trust; unauthorized issuer principal, signed-target–body mismatch, or replayed `jti` on a signed command; active deny-set entry for pubkey | `authorization_denied` | `restricted: authorization denied` | `403`; `Content-Type: text/plain; charset=utf-8`; body `authorization denied\n` |
| required JWKS snapshot, community/Host resolution, restored deny set, ownership state, or durable virtual trust state unavailable | `authorization_unavailable` | `restricted: authorization unavailable` | `503`; `Content-Type: text/plain; charset=utf-8`; body `authorization unavailable\n` |

A denial decided on a WebSocket upgrade is the HTTP response in place of `101`.
A denial decided on a protected HTTP request is the HTTP response.
A denial decided after a WebSocket connection is established is the Nostr text.
Responses contain no free text, reason code, issuer, subject, key, claim, or
timing hint.  [FI-TRACE-DENIAL-ORACLE]

Raw assertions, `iss`, `sub`, email, display name, and private claims MUST NOT
appear in public events, tags, filters, discovery, logs, metrics, or traces,
with two exceptions.  A relay's verified profile (kind:30382, signed by the
relay key; see [profile search](../profile-search.md)) MAY carry the fields the issuer
marked publishable: exactly the fields that kind:30382 publishes on that
relay.  A client MAY copy its own verified `username`,
`display_name` or `full_name` from that profile into its own kind:0 on the
same relay, with or without a prompt.  The copy reveals nothing the
relay's kind:30382 does not already publish on that relay, so it is not
the implicit disclosure NIP-FA bars.  A copied name stays self-asserted: clients MUST
derive verification only from the relay-signed kind:30382, never from a
kind:0.  [FI-TRACE-PRIVACY-NONPUBLIC]

## Out of scope

The following are issuer and deployment concerns.  This spec defines no
normative behavior for them:

- Identity↔key registry, key ownership records, and the one-identity one-key
  constraint: issuer-side.
- Key rotation, re-enrollment after device loss: issuer-side.
- Per-session (`sid`-level) revocation: issuer-side.  The relay's revocation
  primitive is pubkey-scoped and community-wide, keyed `(iss, target_pubkey)`
  (see Admin disconnect API).  If an issuer revokes an entire identity, it
  disconnects each key it has asserted for that identity.  A disconnect of an
  owner key also covers that owner's agent keys.
  Individual session/device logout is handled by assertion expiry within the
  configured TTL window.
- Revocation signaling to the issuer/IdP: issuer-side; the issuer stops
  issuing assertions, which closes the relay window within assertion TTL.
- Directory integration and account-offboarding automation: issuer-side.
- Audit logging beyond what the relay operator chooses to retain: issuer-side.
- Delegation other than "Agent keys": out of scope.

## Discovery

A relay SHOULD advertise core support in NIP-11 as:

```json
{
  "limitation": { "federated_identity": true },
  "federated_identity": {
    "core": "client-attached",
    "assertion_freshness": {
      "class": "offline-jwt",
      "maximum_residual_upstream_revocation_seconds": null
    }
  }
}
```

A multi-community relay MAY additionally publish a host-specific top-level
`requires_nip_fi` boolean. This expresses mandatory admission evidence, separately
from support for the protocol. Capability is advertised when the relay evaluates
NIP-FI evidence for that host or the host requires it. Required hosts therefore
retain both existing capability fields and the descriptor above; hosts that
evaluate evidence without requiring it still advertise capability.
Root NIP-11 and `/info` MUST agree and use `Cache-Control: no-store`. An unknown or
non-serving Host returns generic 404; unavailable host policy returns 503.

`maximum_residual_upstream_revocation_seconds` is `null` for the
`offline-jwt` class because this spec provides no unconditional finite
upstream-revocation bound.  The deny-until-TTL mechanism closes the
reconnect window when the issuer issues a well-formed disconnect command
and the relay retains the entry, but neither condition is guaranteed by
the protocol: `until` is an upper ceiling on deny duration, not a lower
bound ensuring denial outlasts all live assertions; a past or short
`until` is valid; and a relay restart MAY forget active entries.  If the
issuer stops issuance after a successful deny, the residual ceiling is
`max(0, min(exp, iat + maximum_assertion_age) - now)` — but this is an
issuer-operational property, not a protocol invariant this field can
advertise unconditionally.

Discovery MUST NOT state issuer URLs, audiences, claim names, tenant IDs, or
deployment-local identifiers.  [FI-TRACE-DISCOVERY-PRIVATE]

## Behavioral oracles

| ID | Required outcome |
|---|---|
| `FI-TRACE-TRANSPORT-CLOSED` | Exact one-header input succeeds for either authorized scheme. Missing, repeated, combined, malformed, mixed-scheme, oversized, and fallback variants deny. A kind-27236 assertion cannot substitute for a possession proof or a disconnect command. |
| `FI-TRACE-ASSERTION-VALIDATION` | Valid boundary input passes; each signature, key-selection, issuer, audience, time, size, and missing-configuration negative denies; a missing or unavailable community configuration denies `authorization_unavailable`; a known-but-community-unauthorized issuer denies `evidence_rejected` without touching its key source, indistinguishably from an unknown issuer, including when that issuer's snapshot is unavailable; an issuer authorized only for community A cannot authorize community B merely by signing an assertion with community B's audience; an assertion for community A presented on a `Host` resolved to community B denies on the community binding; an unknown, ambiguous, or unresolvable `Host` denies `authorization_unavailable`. |
| `FI-TRACE-TOKEN-CLASS` | `at+jwt`, `nip-fi+jwt`, and `nip-fi-agent+jwt` pass only their selected class; ID tokens, wrong or generic types, `nip-fi-agent+jwt` under an `at+jwt` policy, and cross-class fallback deny. |
| `FI-TRACE-AGENT-OWNER` | A `nip-fi-agent+jwt` with a valid `nostr_owner_pubkey` distinct from `nostr_pubkey` passes verification and records that owner; a `nip-fi-agent+jwt` whose `nostr_owner_pubkey` is absent, malformed, or equal to `nostr_pubkey` denies `evidence_rejected`; a `nip-fi+jwt` or `at+jwt` carrying `nostr_owner_pubkey` with any value denies `evidence_rejected`; an agent assertion denies when the community bans the asserted key or the owner, or the issuer has denied either key, even when the asserted key is itself authorized; an asserted key already associated with a different owner in the community denies `authorization_denied`; an agent whose key is not itself authorized is admitted only while its owner is authorized in the community. |
| `FI-TRACE-ASSERTION-KEY-MISMATCH` | Mismatch between the asserted key and the key proven by NIP-42 or HTTP possession proof denies with `authorization_denied`. |
| `FI-TRACE-JWKS-ADD` | A key added to the JWKS is accepted after the next snapshot refresh. |
| `FI-TRACE-JWKS-REMOVE` | Connections verified under a removed key deny on next revalidation or reconnect. |
| `FI-TRACE-DEPENDENCY-FAIL-CLOSED` | An unreadable JWKS snapshot denies `authorization_unavailable`; no fallback to possession proof alone. |
| `FI-TRACE-LEASE-BOUND` | A session closes at its earliest deadline; equality at any deadline is expired. |
| `FI-TRACE-DENY-SET` | A pubkey in the deny set is denied `authorization_denied` on admission until `now >= until` when the entry covers the assertion — a whole-key entry covers every assertion, a cutoff entry only those with verified `iat <= C`, so `iat = C` denies and `iat = C + 0.5` admits; an expired or absent entry does not deny; a disconnect with C closes only sessions with `iat <= C`, and a session with `iat > C` survives every redelivery unless a stronger active merged entry widens the close scope (see Deny scope); a whole-key entry beats a same-deadline cutoff and the later of two cutoffs wins, in either order; an entry that expires before a merge is applied contributes nothing to it; a past-`until` command performs its scoped close — absent an active same-key entry it creates no future denial, while an active entry remains unchanged under the merge rule; a deny-set-full command is rejected `503` without closing sessions and without removing any existing entry; capacity is evaluated per issuer — one issuer's capacity exhaustion MUST NOT reject another issuer's command; a connection within the effective close scope that passes the deny-set check before a concurrent deny-entry insertion but completes admission after MUST still be terminated (the session's proven `k` and admitting issuer are registered before the deny-set check, ensuring the close scan catches it); a registered-but-not-admitted connection caught by the close scan MUST be cancelled terminally and MUST NOT later be admitted; a disconnect command from one issuer MUST NOT close a same-key connection registered under a different issuer, whether or not admission has completed; two overlapping commands for the same `(iss, pubkey)` in either delivery order result in `until = max(until_A, until_B)` — delivery order does not shorten the longer deny; a past-`until` command arriving over an active entry leaves the active entry's `until` unchanged; a successful disconnect responds `{"disconnected": true}` regardless of how many sessions were closed; the deny entry applies across all communities served by the relay under that issuer. |
| `FI-TRACE-DEFERRED-ACTIONS` | A disconnect command commits its durable disconnect record atomically with its replay claim (including immutable historical rows for past-`until` commands without touching active entries or active capacity), closes matching live sessions, and propagates cross-pod before answering `200`; a command whose write fails or exceeds the per-issuer active or retained record bound is rejected `503` (capacity exhaustion leaves `jti` retryable), and a freshly signed retry writes its own record with its own `recorded_at`; a deferred action is not accepted while any process answering disconnect commands for the same storage does not record disconnects, and processes that do not enforce this section do not run against storage holding pending deferred actions; admission times and `recorded_at` use the durable storage clock with admission time no later than the deny-set check; acceptance refuses any fenced admission `authorization_denied` and refuses replacing a fenced-but-unswept pending action while cancelling it; execution re-checks durable disconnect records inside the execution transaction serialized against disconnect recording so a fenced action never commits after `200` and cancels instead; asynchronous sweeps cancel pending fenced actions of the target key and agents it owns under the command's issuer and scope across active communities (never cancelling actions accepted under another issuer or with `iat > C`); a disconnect record is retained until at least `max(recorded_at, until) + L` (plus drift) and thereafter while any pending deferred action it fences remains; a cancelled deferred action is not restored by a later assertion. |
| `FI-TRACE-HTTP-INGRESS` | A protected HTTP request with both valid headers and matching pubkeys is admitted; absent, mismatched, or invalid assertion or NIP-98 event denies; a request presenting only one of the two denies; an active deny-set entry that covers the assertion denies; a route that cannot be classified as exempt is treated as protected; repeated, comma-combined, wrong-scheme, or alternative-credential `Authorization` fields deny `evidence_rejected`; a missing `Authorization` field denies `missing_evidence`; an authorization-relevant body without exactly one matching `payload` tag denies; the NIP-FI administrative API is not a protected surface.  For kind-24242 (Blossom) proofs on media routes: a `t=upload` proof with valid `x`, `server`, `expiration`, and freshness is admitted on `PUT /upload`; a `t=get` proof with valid `server`, `expiration`, and freshness is admitted on `GET\|HEAD /media/{hash…}`; a kind-24242 proof on any other route denies; an upload proof with absent or mismatched `server` tag denies; a read proof with absent or mismatched `server` tag denies; a proof with a duplicate, missing, or out-of-range `expiration` tag denies; a proof dated more than 120 seconds in the future denies; a proof older than 120 seconds denies; key mismatch between the asserted key and the kind-24242 event pubkey denies; an active deny-set entry that covers the assertion denies. |
| `FI-TRACE-DENIAL-ORACLE` | Each public-class row produces its exact fixed bytes; all private-state rows compare byte-identical. |
| `FI-TRACE-DISCOVERY-PRIVATE` | Complete discovery bytes do not expose issuer, audience, or deployment-private state. |
| `FI-TRACE-CROSS-DOMAIN-COLLISION` | Equal `sub` values under different `iss` values remain distinct identities. |
| `FI-TRACE-PRIVACY-NONPUBLIC` | Private identity does not enter public surfaces. |

The [NipFi model](../spec/NipFi.tla) follows one virtual admission in a
host-bound community. It varies the list in a second community independently.
It abstracts signature, pairing, and time checks into evidence and freshness.
It tracks one representative add command across removal and redelivery.
The [disconnect model](../spec/NipFiDisconnect.tla) follows two pods, root
and audio sockets, and two generations of a grant, retired either by one
removal or by switching the whole list off. It checks safety before and after
a peer scan without imposing a delivery or polling deadline.

| Model decision | [Replay action](../../crates/buzz-conformance/src/nip_fi.rs) | [Relay observation](../../crates/buzz-relay/src/conformance/nip_fi.rs) when tracing is enabled |
|---|---|---|
| Enable, disable | `Enable`, `Disable` | Authenticated operator switches answered by the store. |
| Add, regrant, remove | `Grant`, `Remove` | Signed edits with the transaction's roster role and outcome. |
| Admit | `Verified` then `Admit` | A verified virtual assertion on HTTP, root WebSocket or audio has exactly one terminal allow or deny for the same session, community and transport. Earlier refusals have no such pair. |
| Record an owner | `OwnerLink` | Fixture only. Linking ends live Client use. Previously accepted work retains its grant and still needs release checks. |
| Use live, enqueue, release | `Use(Live)`, `Use(Enqueue)`, `Execute` | Fixture only. Replay infers generation changes from committed policy actions. |
| Read authoritative state, close sockets | No dedicated action | Exercise failed reads and actual socket effects in relay tests. |

A runtime witness must exercise the decision and observe its effect. Replay
must be independent of the relay's policy helpers and fail when a required
decision is absent. Each required decision needs a distinct observation for
its transport. The [fixtures](../../crates/buzz-conformance/tests/nip_fi_fixtures.rs)
test the checker. Implementation tests also cover parsing, cryptography,
transport behavior, and the cases without emitted observations. The
[compatibility model](../spec/NipFiCompatibility.tla) compares the protected
HTTP assertion guard and WebSocket upgrade gate on main (`aa6b70a7c`) and
the virtual issuer implementation. It assumes a served host, healthy dependencies and stable
policy. A JWT miss means a confirmed absent binding. Required shadow
communities follow enforce. A mixed neighbor can change its binding and
list independently.

| Request | Comparison at the assertion gate |
|---|---|
| No attached evidence or Bearer | Same pass or deny decision. Under enforcement on a JWT-unmapped host, only an enabled list with at least one active key changes 503 to 401 for missing evidence or 403 for Bearer. Other modeled denial classes stay the same. |
| Explicit Nostr | Off and optional shadow previously passed through. Enforce previously returned 403 on a JWT binding and 503 without one. Now valid evidence for a listed principal on an enabled host passes as virtual, otherwise the gate returns 403. |
| Any request in deny-protected | Both return 503. |

Passing this gate leaves possession proof and application permissions to
later checks. The comparison abstracts evidence validation to its result
and excludes startup configuration, exempt routes, ordinary event publishing,
shadow telemetry and downstream effects. Those require separate tests.

| ID | Model invariant | Required outcome |
|---|---|---|
| `FI-TRACE-VIRTUAL-SELF` | `SelfTrusted` | A trusted key proves possession and is classified as Client on HTTP and WebSocket. An unlisted key or an assertion signed by a key other than the proven actor denies. A listed key with a recorded owner cannot self-admit in that community. |
| `FI-TRACE-VIRTUAL-DELEGATION` | `DelegationTrusted` | An agent with valid scoped NIP-OA evidence from an explicitly trusted owner is classified as Agent with that owner. A listed owner can also sign in as Client. An unlisted agent can sign in under a listed owner with valid evidence. Missing, malformed, out-of-scope or expired owner evidence, an unlisted owner, or a conflicting recorded owner denies delegated admission. A listed Client key presenting invalid delegation evidence cannot fall back to Client admission. |
| `FI-TRACE-VIRTUAL-COMMUNITY` | `CommunityBound` | Evidence for community A denies on B, including when both communities list the same key. A key listed only in A cannot sign in for B even with a valid assertion naming B. Enablement and the applicable allowlist are both required, including for dynamically provisioned communities. Unknown or ambiguous Host resolution cannot bind an assertion. |
| `FI-TRACE-VIRTUAL-AUTHORITY` | `AuthoritySeparated` | Only the operator changes enablement. While enabled, only the bound community’s owner or admins can add or remove keys. Operator status alone, authority in a different community, and an entry edit while disabled all deny without mutating the list. Wrong audience, NIP-98 body or signer mismatch, and replay all leave the list unchanged. A valid first add succeeds with an empty list in enforce mode. Ordinary HTTP and WebSocket access remain gated. Reads stay scoped to the bound community. |
| `FI-TRACE-VIRTUAL-MEMBERSHIP` | `MembershipIndependent` | Both Client and Agent admission still require any applicable independent membership and permission checks. Adding a key to a policy never mutates a roster. Membership alone never grants virtual issuer admission. A banned actor or owner is denied. |
| `FI-TRACE-VIRTUAL-LIVE-TRUST` | `LiveTrustCurrent`, `StateAvailable`, `ImmediateRevocation`, `ScopedDisconnect` | With peer notification withheld, removal and disablement refuse the next HTTP request, WebSocket admission, and live REQ or EVENT under a revoked grant. Root and audio sockets match by issuer, actor or verified owner, and revoked generation. A session under another issuer or a fresh grant survives delayed closure. |
| `FI-TRACE-VIRTUAL-DEFERRED-TRUST` | `DeferredTrustCurrent`, `StateAvailable` | A send accepted before assertion expiry and before its NIP-OA deadline can execute at or after those deadlines while trust and permissions still hold. Enqueue at either deadline denies. Removal and disablement both fence past admissions across processes and restarts, including after re-add or re-enable. |

## Security considerations

**Assertion theft.** A stolen assertion cannot authorize without also proving
possession of the asserted key through NIP-42 or an accepted HTTP proof.
This binding prevents assertion replay with another key.

**TTL window after revocation.** Offline JWT verification means the relay
cannot observe IdP-side revocation until the current assertion expires.  The
deployment MUST configure a `max_connection_lifetime_seconds` and
assertion TTL consistent with the organization's acceptable revocation latency.

For upstream revocation without an explicit disconnect call (issuer stops
issuing assertions; no active session termination), access persists until the
live session's effective authority deadlines expire.  After the session closes
naturally, a reconnect requires an assertion that remains valid when reverified.
Previously issued assertions that have not yet expired remain valid for
reconnection until `min(exp, iat + maximum_assertion_age)` (subject to possible
earlier termination from a snapshot refresh failure, hard-deadline expiry without
key replacement, or signing-key removal).  Stopping issuance prevents minting
assertions that extend this window; it does not invalidate already-issued
assertions.  If the issuer continues issuing assertions, access continues.

For the deny-until-TTL disconnect model (issuer issues a successful disconnect
call with an `until` timestamp), the relay inserts a deny entry for the target
pubkey with expiry `until` and the command's scope, then closes all matching
connections synchronously.
Here, matching means connections registered under that issuer whose proven `k`
equals that target pubkey or whose recorded owner equals the target pubkey,
and whose admitting assertion falls in the close scope, whether or not
admission has completed; disconnect
cancellation is terminal, so a cancelled in-progress connection MUST NOT be
subsequently admitted.  Connections registered under another issuer are not
affected.  Any subsequent admission attempt for that pubkey under the same issuer
whose assertion the entry covers is denied `authorization_denied`
until `now >= until`.  A cutoff entry lets assertions issued after C in at
once; its security rests on the issuer duty in Deny scope.  The `until` ceiling enforced by the relay is
`now + skew + maximum_assertion_age`; this limits how long a deny entry may last —
it does not ensure denial outlasts all live assertions.  A short or past
`until` is valid, and if the issuer continues issuing after the entry
expires, access resumes.  The issuer SHOULD set `until` to outlast the
longest still-live assertion it has issued to ensure no unexpired assertion
slides through the expiry boundary; this is an operational recommendation,
not a protocol invariant.

A relay that holds the deny set only in memory clears it on restart; a relay
that keeps it in shared storage restores active entries before admitting
protected connections.  For memory-only relays, the issuer SHOULD re-push
still-active entries on observed restart, but re-push is not required and
carries no specified completion bound.  If the issuer stops issuing
assertions and re-push completes before any expired-entry reconnection
attempt, the residual exposure after restart is bounded by
`max(0, min(exp, iat + maximum_assertion_age) - now)`.  If the issuer
continues issuing or re-push does not complete in time, that formula does
not apply and access may continue beyond it.

**Deferred actions.** A deferred action executes with no live session, so
session expiry never stops it. For JWT admissions, a disconnect command
writes the durable record that cancels matching actions and fences the
admissions the command covers, in every relay process and across restarts.
An issuer that only stops issuing assertions leaves accepted deferred actions
pending. A deployment that enables deferred actions in a community that requires
NIP-FI MUST have each authorized JWT issuer send a disconnect command when an
identity loses access. A community ban of the key remains available to the
relay operator.

**HTTP ingress bypass.** Without the pairing rule, a principal holding an
active key can mint fresh NIP-98 events indefinitely and retain HTTP access
for as long as the key remains accepted — the assertion TTL provides no
bound when the assertion is never examined.  The pairing rule closes this
gap by requiring assertion verification on every protected HTTP request.
The per-request re-verification model means there is no cached admission
window; a deny-set entry takes effect on the very next request.

**JWKS SSRF.** `public_https` MUST validate an HTTPS URI, reject every
resolved address on its IP deny-list, pin the checked address to prevent DNS
rebinding, and deny redirects. The IP deny-list covers the complete IANA
Special-Purpose address registry. The `mesh` address allow-list and operator
security boundary are defined in the [JWKS snapshot contract](#jwks-snapshot).
Both modes MUST resolve once, validate every answer before pinning the first
permitted address, disable proxies, deny redirects, enforce a 10-second
whole-fetch deadline, cap the streamed response at 512 KiB, reject non-2xx
responses, and provide no fallback network path.

**Issuer compromise.** A compromised assertion issuer can impersonate any
identity but cannot prove possession of the assertion-named Nostr key.  The NIP-42
proof remains an independent control.

**Algorithm confusion.** The verifier enforces asymmetric algorithms only;
`alg=none` and symmetric algorithms deny.  The exact `kid`-based key selection
is bounded before any attacker-controlled lookup.

## Sources

- NIP-42 authentication: <https://github.com/nostr-protocol/nips/blob/6d2979b3f503a8539c983efbcdcf901bbcf9ed23/42.md>
- NIP-98 HTTP authorization: <https://github.com/nostr-protocol/nips/blob/ae0fd96907d0767f07fb54ca1de9f197c600cb27/98.md>
- JWT BCP: <https://www.rfc-editor.org/rfc/rfc8725>
- JWT access-token profile: <https://www.rfc-editor.org/rfc/rfc9068>
- Resource Indicators for OAuth 2.0: <https://www.rfc-editor.org/rfc/rfc8707>
- DPoP: <https://www.rfc-editor.org/rfc/rfc9449>

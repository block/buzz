NIP-OA v2
=========

Extensible, Post-Quantum Owner Attestation and Agent Grants
-----------------------------------------------------------

`draft` `optional`

**Protocol dependencies:** NIP-01, NIP-11, NIP-42, NIP-OA (v1), NIP-AA, NIP-PQ (draft), and optionally NIP-FI and NIP-FA.

## Abstract

NIP-OA v2 replaces the inline signature in NIP-OA v1's 4-element `auth` tag with a stored **Agent Grant event (`kind:4610`)**, a **Grant Revocation event (`kind:4611`)**, and a short ~160-byte **`["auth", "v2", "<root_issuer>", "<grant_id>", "<aud>"]`** pointer tag carried on agent events.

Instead of pasting an owner's full cryptographic signature onto every chat message an agent sends, the owner publishes one signed `kind:4610` grant event and the agent points to that event's hash (`grant_id`). Verifiers fetch and check the grant once, then cache the result by `grant_id`. Moving the signature onto a standard Nostr event lets grants use classical `NIP-01` (`v0`) or post-quantum `NIP-PQ` (`v1`) signatures without bloating chat messages, gives every grant a stable ID for immediate revocation and bounded child-agent delegation, scopes each grant to an explicit relay audience and purpose list, and separates *who owns an agent* from *who holds owner authority in authorization decisions*.

## Motivation and design rationale

In NIP-OA v1 (`["auth", "<owner-pubkey>", "<conditions>", "<sig-hex>"]`), the `auth` tag on a message is the entire credential: the owner signs a short string naming the agent's key and optional `kind=` or `created_at` bounds, and the agent copies that full signature onto every event it publishes. There is no separate record of the authorization and no identifier for it. As agents began operating under post-quantum signatures (`NIP-PQ`), enterprise federated identity (`NIP-FI`), and multi-agent delegation, five limitations in that inline design became clear.

First, putting the signature inline on every message locks NIP-OA v1 to small 64-byte `secp256k1` Schnorr signatures. Under `NIP-PQ`, a single `ML-DSA-65` (`0x01`) or hybrid `secp256k1+ML-DSA-65` (`0x02`) signature witness is roughly 7 KB on the wire, and future hash-based or multi-party `NIP-PQ` suites are larger still. Repeating multi-kilobyte signatures inside every chat message would inflate routine traffic for no security gain, whereas signing a single `kind:4610` event once keeps every chat message at ~160 bytes regardless of signature algorithm.

Second, because a v1 tag has no identifier, an owner who hands one out—especially with empty conditions (`""`), as existing desktop runtimes do—cannot revoke it early and cannot distinguish a leaf agent from an orchestrator allowed to spawn child agents. Revoking a compromised v1 credential requires either waiting for a `created_at<` timestamp to pass or removing the owner's own account from the relay, and adding recursive delegation lookup to existing v1 tags would silently expand authority that owners never meant to grant. Giving each v2 grant its own `grant_id = event.id` enables immediate per-grant (and subtree) revocation via `kind:4611`, as well as explicit `parent_grant` chains with a countdown depth budget (`max_delegation_depth`).

Third, a v1 tag says nothing about *where* it is valid or *what* it is for, and its `&`-joined `kind=` clauses cannot allow more than one event kind at once (`kind=1&kind=9` matches nothing). A v1 tag created only to show an ownership badge on one relay can be replayed to log into another relay via `NIP-AA`. Version 2 binds every grant to a target community URL (`aud`), an explicit list of uses (`"provenance"` vs. `"admission"`), a multi-kind allowlist (`[0, 1, 9]`), and fail-closed `critical_extensions` for future restrictions such as Git repository or tool boundaries.

Fourth, NIP-OA v1 left an ambiguity that led client and harness code to treat a valid NIP-OA tag—either on an incoming event or on a sender's `kind:0` profile—as owner authority to command running agents, approve canvas instructions, or pass repository checks. In an enterprise community enforcing `NIP-FI`, someone who obtains a user's classical private key (through theft or a future elliptic-curve break) can sign an offline v1 tag for their own key and command the victim's agents under the attacker's own valid `NIP-FI` login, without the victim ever authenticating that delegation through `NIP-FI`. Version 2 draws a hard line: NIP-OA proves who an agent acts for and whether a relay may admit it, never owner authority over another component, and in `NIP-FI` communities legacy v1 tags are rejected outright while v2 grant creation must be tied to an authenticated `NIP-FI` principal session.

Fifth, v1's fixed `<owner-pubkey>` slot leaves no extension hook for future ownership models such as multi-member teams where the relay is untrusted. Rather than forcing future group designs to share a team private key over static-`secp256k1` NIP-44 or invent a separate tag format, NIP-OA v2 defines a pluggable `issuer_profile` contract: core NIP-OA v2 ships complete with `issuer_profile = "key"`, and future companion specifications can register new profiles without changing `kind:4610`, `kind:4611`, or the 5-element `auth` tag.

## Definitions

The key words "MUST", "MUST NOT", "REQUIRED", "SHALL", "SHALL NOT", "SHOULD", "SHOULD NOT", "RECOMMENDED", "MAY", and "OPTIONAL" in this document are to be interpreted as described in RFC 2119.

This specification inherits **`v0` event**, **`v1` event**, **`base64url`**, **`is_off_secp256k1(b)`**, and **`suite_id`** from `NIP-PQ`.

- **Grant (`kind:4610`)**: An immutable, signed Nostr event (`v0` or `v1`) in which an issuer authorizes an agent key (`subject`) for specific purposes and constraints. Its identifier is `grant_id = event.id`.
- **Issuer (`issuer`)**: The 32-byte identifier of the principal the agent represents. Under `issuer_profile = "key"`, `issuer` is the `pubkey` that signed the grant. Under future extension profiles, `issuer` is a profile-defined 32-byte off-curve identifier while `grant.pubkey` is the key authorized by that profile to mint grants.
- **Subject (`subject`)**: The 32-byte Nostr pubkey (`v0` or `v1`) of the agent receiving the grant.
- **Audience (`aud`)**: Either a canonical community origin URI `https://host[:port]` (lowercase scheme, lowercase ASCII A-label host or bracketed RFC 5952 IPv6 address, default port `443` omitted, and no path, query, fragment, or trailing slash—matching `NIP-FI` and `NIP-FA`) or `"*"` for public, relay-agnostic agents.
- **Purposes (`purposes`)**: A non-empty set of permitted uses for the grant. Core values are `"provenance"` (displaying who the agent acts for) and `"admission"` (`NIP-AA` virtual relay login). Owner authority to command an agent or approve privileged actions is never a NIP-OA purpose.
- **Lineage chain**: An ordered chain of grants $[G_0, G_1, \dots, G_d]$ of depth $0 \le d \le \text{MAX\_DELEGATION\_DEPTH}$ (where `MAX_DELEGATION_DEPTH = 4`), in which $G_0$ is the root grant (`parent_grant == null`) and each child grant $G_i$ ($i \ge 1$) sets `parent_grant = G_{i-1}.id` and is signed by the parent's subject key ($G_{i-1}.\text{subject}$).
- **Critical extension**: A policy entry in `critical_extensions` that a verifier MUST understand and enforce; any unrecognized key causes verification to fail closed.
- **Issuer profile (`issuer_profile`)**: A named rule set telling verifiers how to check who may mint grants for `issuer`, who may revoke them, and whether `issuer` counts as an active relay member.

## Grant and revocation events

### Agent grant (`kind:4610`)

A grant is a regular (immutable, non-replaceable) `kind:4610` event signed under `NIP-01` (`v0`) or `NIP-PQ` (`v1`). It uses standard NIP-01 single-letter lookup tags (`p`, `P`, `e`) so unmodified Nostr relays can index and filter grants without custom query extensions:

- `["v", "2"]` (REQUIRED, exactly one): Protocol version.
- `["p", "<64-char lowercase hex subject>"]` (REQUIRED, exactly one): Agent pubkey receiving the grant (`#p` filter).
- `["P", "<64-char lowercase hex issuer>"]` (REQUIRED, exactly one): Logical owner identifier (`#P` filter). For `issuer_profile = "key"`, this MUST equal `event.pubkey`.
- `["profile", "<issuer_profile>"]` (REQUIRED, exactly one): Profile name (`"key"` for the built-in profile).
- `["aud", "<canonical https://host[:port] or *>"]` (REQUIRED, exactly one): Target community or wildcard.
- `["purpose", "<purpose>"]` (REQUIRED, one or more): One tag per entry in `content.purposes`, with no duplicates.
- `["e", "<64-char lowercase hex parent_grant_id>", "", "parent"]` (CONDITIONAL): MUST be omitted when `content.parent_grant` is `null`, and MUST appear once when `content.parent_grant` is set (`#e` filter for finding child grants).

Extension profiles MAY define additional tags.

`event.content` MUST be a UTF-8 JSON object containing only the defined fields below, with no duplicate keys at any nesting depth and strict integer encoding (no fractional forms such as `2.0`):

```json
{
  "version": 2,
  "issuer_profile": "key",
  "issuer": "<64-char lowercase hex issuer>",
  "subject": "<64-char lowercase hex subject>",
  "aud": "https://community.example.com",
  "purposes": ["provenance", "admission"],
  "parent_grant": null,
  "max_delegation_depth": 0,
  "constraints": {
    "kinds": [0, 1, 9],
    "not_before": 1796800000,
    "not_after": 1799392000
  },
  "critical_extensions": {},
  "extensions": {}
}
```

Field rules:

- **`version`**: MUST be the integer `2`.
- **Tag agreement**: `issuer_profile`, `issuer`, `subject`, `aud`, `purposes`, and `parent_grant` MUST match the event tags above with exact tag counts; any mismatch, unknown top-level or `constraints` field, missing required field, or duplicate JSON key MUST reject the grant.
- **`subject`**: MUST differ from both `issuer` and `event.pubkey` (an agent cannot authorize itself).
- **`purposes`**: Non-empty array of unique lowercase ASCII strings. Verifiers MUST NOT treat future purpose strings as implying `"provenance"` or `"admission"`.
- **`max_delegation_depth`**: Integer in `0..=4` (`MAX_DELEGATION_DEPTH`). A value of `0` means the agent is a leaf and cannot issue child grants.
- **`constraints`**: Optional JSON object (or `null`/omitted) restricting events using the grant:
  - `kinds`: Optional non-empty array of unique integers in `0..=65535`. An event matches if its `kind` is in the list; if `kinds` is omitted or `null`, all kinds are allowed.
  - `not_before` / `not_after`: Optional integers in `0..=4294967295`. When set, an event's timestamp MUST satisfy `not_before <= event.created_at < not_after` (with `not_before < not_after` when both are set).
- **`critical_extensions`**: JSON object mapping namespaced keys (for example, `"nostr.git.repos/v1"`) to constraint values. If any key is unknown or fails validation, the verifier MUST reject the grant.
- **`extensions`**: JSON object for optional display or advisory metadata. Unknown keys MUST be ignored and MUST NOT weaken any check.

### Grant revocation (`kind:4611`)

An authorized revoker permanently cancels a grant—and any child grants beneath it—by publishing an immutable `kind:4611` event:

```json
{
  "kind": 4611,
  "pubkey": "<revoker_pubkey>",
  "tags": [
    ["v", "2"],
    ["e", "<64-char lowercase hex grant_id>", "", "revoke"],
    ["p", "<64-char lowercase hex subject>"]
  ],
  "content": "agent key rotated",
  "sig": "..."
}
```

A `kind:4611` event revokes grant `G` if and only if all three conditions hold:

1. Its `id` and `sig` verify under `NIP-01` (`v0`) or `NIP-PQ` (`v1`), and use a post-quantum `v1` signature whenever community or profile policy sets `pq_only`.
2. It carries exactly one `["v", "2"]` tag, one `e` tag equal to `["e", G.id, "", "revoke"]`, and one `p` tag equal to `["p", G.subject]`, so lookups by either `#e` or `#p` find it reliably.
3. `revocation.pubkey` is currently authorized to revoke `G` under `G.issuer_profile`, or is currently authorized under `G_j.issuer_profile` to revoke an ancestor grant $G_j$ ($0 \le j < i$) in `G`'s chain. Under `"key"`, this means `revocation.pubkey` equals `G.pubkey` (or `G_j.pubkey`).

Revocation scope and historical semantics:

- **Forward effect and v1 downgrade block:** Once revoked, `G.id` (and every descendant grant in its subtree) MUST be rejected for all new `NIP-AA` logins, active sessions, scheduled-send releases, and newly ingested events. On transitional relays that still accept legacy 4-element NIP-OA v1 tags, a valid `kind:4611` revocation for `G` MUST also invalidate all legacy v1 tags for the `(owner == G.issuer, agent == G.subject)` pair so a revoked agent cannot fall back to an older saved unconditional v1 tag. Re-authorizing the same agent key later requires publishing a fresh `kind:4610` grant (which yields a new `grant_id`).
- **Historical provenance and archival:** Revocation stops future use of `G`; it does not rewrite authorship or strip provenance from historical events that a relay accepted before the revocation was recorded, and a revoked or expired `kind:4610` grant still serves as valid historical ownership evidence when an owner archives a retired agent under `NIP-IA`.
- **Immutability against `kind:5` deletion:** Relays supporting NIP-OA v2 MUST reject or ignore NIP-09 (`kind:5`) deletion requests targeting `kind:4610`, `kind:4611`, and any registered `issuer_profile` state kinds so revocations and audit history cannot be erased, and SHOULD exclude `kind:4610` JSON payloads from NIP-50 chat search indexes.

## Compact `auth` tag and grant delivery

Agents reference a NIP-OA v2 grant on their events using a 5-element `auth` tag:

```json
["auth", "v2", "<64-char lowercase hex root_issuer>", "<64-char lowercase hex grant_id>", "<aud>"]
```

An event MAY carry zero or one `auth` tag; if more than one `auth` tag is present, verifiers MUST treat the event as having no valid `auth` tag. Verifiers distinguish v1 and v2 by element count and `tag[1]`:

- **4 elements (`["auth", "<owner-hex>", "<conditions>", "<sig-hex>"]`):** Legacy NIP-OA v1, checked under NIP-OA v1 rules (where still permitted by community policy) with an implicit delegation depth of `0` and subject to the `kind:4611` `(issuer, subject)` downgrade block above. A v1 tag MUST NOT act as `parent_grant` for any v2 grant.
- **5 elements with `tag[1] == "v2"`:** NIP-OA v2, where `tag[2]` is the root owner `G_0.issuer`, `tag[3]` is the leaf `grant_id` (`G_d.id`), and `tag[4]` is `G_d.aud`.
- Any other `auth` tag format is invalid and MUST be rejected.

Relays store `kind:4610` grants and `kind:4611` revocations as normal queryable events (`ids`, `#p`, `#P`, `#e`) rather than embedding grant payloads inside user profiles. Agents SHOULD, however, attach the 5-element `["auth", "v2", ...]` pointer tag to their `kind:0` profile event (and include `0` in `constraints.kinds`), because UI profile badges, owner message-management actions, and external services such as webhook gateways read the agent's `kind:0` profile to learn which `grant_id` to look up and check for revocation.

Owners SHOULD publish `kind:4610` to the target relay when creating the agent so `grant_id` is already stored before the agent connects. HTTP clients authenticating with `NIP-98` (`kind:27235`) or Blossom (`kind:24242`) can then pass the ~160-byte v2 `auth` tag either inside the signed auth event or in a single `x-auth-tag` HTTP header (rejecting requests with repeated `x-auth-tag` headers) without pushing HTTP headers past reverse-proxy size limits.

When an agent connects over `NIP-42` (`kind:22242`) to a verifier that may not yet have cached its grant chain, it MAY attach at most one `["oa_chain", "<base64url(UTF-8 JSON)>"]` tag encoding `{"grants": [G_0, ..., G_d], "profile_proof": ...}` within `MAX_OA_CHAIN_BYTES` (`131072` bytes RECOMMENDED). `oa_chain` is strictly a transport cache-fill: verifiers validate every grant in `oa_chain` identically to stored grants, MUST still check local `kind:4611` revocations for every grant in the chain, and MUST NOT treat in-band delivery as bypassing `NIP-FI` authenticated grant enrollment. Protocols verified completely offline without relay access—such as `NIP-GS` Git commit signing—require a companion `NIP-GS` `v=2` envelope specification with its own size budget to bundle `[G_0, ..., G_d]` directly.

## Verification, delegation chains, and `NIP-AA` v2

Let `MAX_DELEGATION_DEPTH = 4` be the protocol-wide maximum delegation depth and `MAX_GRANT_BYTES = 65536` be the maximum byte size of a single `kind:4610` event.

Each registered `issuer_profile` supplies three checks to the core verifier:
1. `verify_grant_authority(G)` — confirms `G.pubkey` was authorized to mint `G` for `G.issuer` and returns a handle to any live profile state that can later invalidate `G`;
2. `verify_revocation_authority(G, R)` — confirms `kind:4611` event `R` is authorized under current profile state to revoke `G`; and
3. `is_owner_active_member(G, member_store)` — confirms `G.issuer` counts as an active relay member for `NIP-AA` login.

### Checking a single grant `G`

1. Confirm `G.kind == 4610`, byte length $\le \text{MAX\_GRANT\_BYTES}$, and valid `id` and `sig` under `NIP-01` (`v0`) or `NIP-PQ` (`v1`). If local policy requires `pq_only`, require both `G` and `G.subject` to use `NIP-PQ` `v1` keys.
2. Parse `G.content` strictly; confirm `version == 2`, exact tag counts and tag-to-JSON equality, valid `aud` syntax, `subject != issuer`, `subject != G.pubkey`, and `0 <= max_delegation_depth <= 4`.
3. If `G.parent_grant == null` (a root grant), confirm `G.issuer` is not itself a delegated agent key (any key with a recorded owner on the verifier MUST NOT issue a root grant, preventing a leaf agent with `max_delegation_depth == 0` from resetting its depth budget).
4. Check every entry in `G.critical_extensions`, failing immediately on any unknown key or failed check.
5. Run `verify_grant_authority(G)` for `G.issuer_profile` (under `"key"`, confirm `G.pubkey == G.issuer`; reject unsupported profiles).
6. Confirm `G.id` has not been revoked by a valid `kind:4611` event or profile state update.

### Checking a delegation chain $[G_0, \dots, G_d]$ on an event `E`

A verifier checks `E` against a configured `expected_aud` (the verifier's canonical `https://host[:port]` community URI, or `null` only in relay-agnostic contexts) and a required `purpose` (`"provenance"` or `"admission"`):

1. Verify `E`'s own Nostr `id` and `sig` before inspecting its `auth` tag (requiring a `v1` signature on `E` when `pq_only` is active).
2. Confirm $0 \le d \le 4$, no repeated `grant_id` or pubkeys anywhere in the chain (no cycles), `G_0.parent_grant == null`, `G_0.issuer == E.auth.root_issuer`, `G_d.id == E.auth.grant_id`, `G_d.subject == E.pubkey`, and `G_d.aud == E.auth.aud`.
3. Run the single-grant check above on each grant $G_0 \dots G_d$.
4. For every parent-to-child link $(G_{i-1}, G_i)$ ($1 \le i \le d$), confirm that permissions only stay the same or narrow:
   - `G_i.parent_grant == G_{i-1}.id` (v1 tags can never be parents);
   - `G_i.issuer_profile == "key"` and `G_i.pubkey == G_{i-1}.subject` (only the parent's agent key may delegate further, unless a profile explicitly defines sub-delegation);
   - `G_{i-1}.max_delegation_depth > 0` and `G_i.max_delegation_depth < G_{i-1}.max_delegation_depth` (strictly shrinking depth counter);
   - `G_i.aud` equals `G_{i-1}.aud`, or narrows `G_{i-1}.aud == "*"` to a specific `https://host[:port]` URI;
   - `G_i.purposes` is a subset of `G_{i-1}.purposes`;
   - if `G_{i-1}.constraints.kinds` is non-null, `G_i.constraints.kinds` is also non-null and a subset of it; and
   - if `G_{i-1}` sets `not_before`, `G_i` sets `not_before >= G_{i-1}.not_before`; if `G_{i-1}` sets `not_after`, `G_i` sets `not_after <= G_{i-1}.not_after`.
5. Confirm `G_d.aud` matches `expected_aud` (or `G_d.aud == "*"` when the verifier allows wildcard audiences), `purpose` is in `G_d.purposes`, `E.created_at` satisfies `[G_d.not_before, G_d.not_after)`, and **every** critical extension declared in any grant $G_0 \dots G_d$ succeeds. When checking `"provenance"`, `E.kind` MUST also be permitted by `G_d.constraints.kinds`.

Clients displaying provenance for a delegated agent MUST show `E.pubkey` as the message author while clearly distinguishing the root owner (`G_0.issuer`) from intermediate parent agents (`G_0.subject ... G_{d-1}.subject`).

### `NIP-AA` v2 relay admission rules

When a relay verifies `"admission"` on a `NIP-42` (`kind:22242`) login or an authenticated HTTP request (`NIP-98` `kind:27235` or Blossom `kind:24242`):

- Having `"admission"` in `purposes` authorizes the login handshake or HTTP auth proof itself even if `22242`, `27235`, or `24242` is omitted from `constraints.kinds`, provided the auth event's `created_at` falls within both the relay's freshness window and `[G_d.not_before, G_d.not_after)`, and `is_owner_active_member(G_0, member_store)` succeeds.
- Once connected, the relay MUST enforce `G_d.constraints.kinds`, `[G_d.not_before, G_d.not_after)`, and all chain critical extensions on every `EVENT` the virtual member publishes, and MUST close the WebSocket session when `G_d.not_after` is reached.
- On an `agent_pubkey`'s first authenticated login, the relay MUST pin `(agent_pubkey -> root_issuer)` as that agent's recorded owner for quota aggregation, push and membership checks, owner-managed channel or message actions, and scheduled-send release checks (which MUST re-verify `kind:4611` and profile revocation before releasing a queued message). For non-key extension profiles, owner-management actions check the profile's active authorized principals rather than comparing a user's pubkey directly to `root_issuer`. Later grant renewals with a new `grant_id` under the **same** `root_issuer` are allowed, while claims naming a different `root_issuer` MUST be rejected. Relays MUST NOT pin `agent_pubkey` from an unauthenticated `kind:4610` upload alone, so a bystander cannot claim someone else's agent key before the agent proves possession of it.
- Virtual membership grants relay access only to `E.pubkey` (never inheriting the owner's private channels or admin roles), and relays MUST track every intermediate key in $[G_0, \dots, G_d]$ so banning, removing, or revoking any ancestor immediately disconnects the child agent.

## Ownership versus authorization and `NIP-FI`

### NIP-OA never confers owner authority

A valid NIP-OA credential (`v1` or `v2`) proves who an agent represents (`provenance`) and whether a relay may let it connect (`admission`). No authorization decision—whether instructing an agent (`respond_to`), triggering a relay workflow, approving canvas or template instructions, or evaluating tool and repository permissions—may derive owner authority from an `auth` tag, whether that tag sits on the incoming event or on a `kind:0` profile.

In particular, when an agent harness decides whether an incoming event `E` is allowed to direct agent `A`, it MUST check the key that actually triggered the request (`E.pubkey` on a direct message, or the relay-verified workflow creator key on a relay workflow—never an owner extracted from a NIP-OA tag) directly against `A`'s `respond_to` policy:

- **`owner-only`**: triggering key equals `configured_owner_pubkey`.
- **`allowlist`**: triggering key is listed in `A`'s explicit pubkey allowlist (or an owner-signed updatable allowlist when sibling orchestrator agents are spawned dynamically).
- **`channel-members` (relay-trusted bots)**: triggering key is on the latest relay-signed `kind:39002` member list for the configured control channel.

### Enterprise login binding (`NIP-FI` and `NIP-FA`)

In communities enforcing `NIP-FI`, an offline signature alone MUST NOT create, record, or activate an agent delegation:

1. **Reject v1 tags and wildcard audiences:** Relays and harnesses in `NIP-FI` communities MUST reject legacy 4-element NIP-OA v1 `auth` tags altogether (including for passive owner recording), reject wildcard `aud = "*"` v2 grants, and require `grant.aud` to equal the community's `https://host[:port]` `NIP-FI` audience URI.
2. **Authenticated grant publication:** A `NIP-FI` relay accepts a root `kind:4610` grant (`parent_grant == null`) only over a connection authenticated with a human/principal `NIP-FI` assertion (`typ == "nip-fi+jwt"`, or an authorized `at+jwt` resource-owner token—never `nip-fi-agent+jwt`) for `grant.pubkey`. A child `kind:4610` grant (`parent_grant != null`) is accepted over the parent agent's active `NIP-FI`-authenticated session when the parent's enrolled grant has `max_delegation_depth > 0`.
3. **Grant enforcement on the `NIP-FI` token path and `NIP-FA` coordination:** On `NIP-FI` relays, presenting `nip-fi-agent+jwt` proves federated identity pairing, while the relay MUST still resolve the agent's enrolled `kind:4610` lineage and enforce its `constraints`, `critical_extensions`, and `kind:4611` revocations rather than bypassing grant checks when `token_owner` is present. Supporting headless and delegated agents in `NIP-FA` requires a companion `NIP-FA` amendment so `/v1/nip-fi/agent-grant` accepts a `kind:4610` grant (or a parent `agent_grant` plus child `kind:4610`) with a body size limit accommodating `NIP-PQ` witnesses, permits re-enrollment under a new `grant_id` after per-grant rotation, and synchronizes `/v1/nip-fi/agent-revoke` with `kind:4611`.
4. **Disconnect cascades across chains:** When an identity issuer calls `NIP-FI`'s `/api/nip-fi/disconnect` endpoint for `(iss, target_pubkey)`, the relay MUST close live sessions and fence pending deferred actions whenever `target_pubkey` matches the agent itself, its `nostr_owner_pubkey`, or any `root_issuer` or intermediate subject key in its NIP-OA v2 lineage $[G_0, \dots, G_d]$.

## Built-in `"key"` profile and extensibility

NIP-OA v2 stays stable while cryptography, policy constraints, and ownership models evolve along three separate hooks: new `NIP-PQ` signature suites work automatically on `kind:4610` and `kind:4611`, new mandatory restrictions plug into `critical_extensions`, and new ownership models register an `issuer_profile`.

Core NIP-OA v2 defines `issuer_profile = "key"`:

- `verify_grant_authority(G)` holds when `G.issuer == G.pubkey`;
- `verify_revocation_authority(G, R)` holds when `R.pubkey == G.pubkey`; and
- `is_owner_active_member(G, member_store)` holds when `G.issuer` is an active NIP-43 relay member.

Because any `v0` or `NIP-PQ` `v1` signing key can serve as `grant.pubkey`, `"key"` covers both personal agents (signed by a user's `v0` or `NIP-PQ` `v1` key and paired with an `owner-only` or `allowlist` harness policy) and relay-trusted corporate bots (signed by a dedicated corporate or relay signing key—`NIP-PQ` `v1` RECOMMENDED, kept separate from symmetric invite-HMAC secrets—and paired with a `channel-members` harness policy over a relay-signed `kind:39002` admin channel). Future companion specifications (for example, relay-untrusted multi-member teams) plug in by registering a new `issuer_profile` name and defining those three checks plus any relay submitter rules for multi-signer events.

## Protocol interoperability and NIP-11 advertisement

Until assigned an upstream NIP number, supporting relays advertise `"nip-oa-v2"` in NIP-11 `supported_extensions`, list supported `issuer_profile` names in `oa_v2_profiles`, and allowlist `kind:4610` and `kind:4611`:

```json
{
  "supported_nips": [1, 11, 42],
  "supported_extensions": ["nip-pq", "nip-oa-v2", "nip-aa-v2"],
  "limitation": {
    "max_message_length": 131072
  },
  "v1_suites": [1, 2],
  "oa_v2_profiles": ["key"]
}
```

Relays MUST serve `sig` strings verbatim on `kind:4610` and `kind:4611` (and MAY use `NIP-PQ` witness normalization on disk).

**Deployment ordering:** Generic NIP-01 software ignores 5-element `["auth", "v2", ...]` tags, **but** strict NIP-OA v1 verifiers reject any `auth` tag whose element count is not 4. Relays, webhook gateways, and verifiers MUST therefore deploy `"nip-oa-v2"` support first, and agents MUST emit 5-element v2 `auth` tags only toward relays that advertise `"nip-oa-v2"` in NIP-11.

## Security considerations and limitations

### Agent-chosen `created_at` versus wall-clock time

Like NIP-OA v1, `not_before` and `not_after` check the event's `created_at` field, which is set by the agent signing the event. A compromised agent key can backdate `created_at` to fit inside an expired window. Relays and harnesses that require real-time expiry MUST also check receipt-time clock skew (`|now - event.created_at| <= max_skew`) and close active `NIP-AA` sessions when `not_after` passes.

### Post-quantum migration and retiring v1

Non-`NIP-FI` relays MAY accept classical `v0` grants and 4-element NIP-OA v1 tags alongside `NIP-PQ` `v1` grants while clients migrate. Because classical `secp256k1` keys remain exposed to quantum key recovery, communities deploying `NIP-PQ` SHOULD turn off legacy NIP-OA v1 and require `pq_only` (`v1` keys and signatures on grants, revocations, subject agents, and operator commands) once migration completes.

### What a single dishonest relay can withhold

No signature format can stop a single malicious relay from dropping a newly published `kind:4611` revocation and serving only older events. Any deployment that does not trust its primary relay to deliver revocations promptly MUST pair short fail-closed `not_after` lifetimes on grants with at least one independent revocation check path (such as a secondary witness relay).

### Caching verified chains safely

Because `kind:4610` events never change once signed, verifiers SHOULD check a grant chain's signatures once and cache the effective permissions by `grant_id`. A cache entry for leaf `G_d.id` MUST, however, retain the full list of ancestor grant IDs `[G_0.id, ..., G_d.id]`, every subject key in the chain, and `G_0`'s live `issuer_profile` state handle, re-checking ancestor revocations and profile validity on every lookup. Clients fetching unknown `grant_id` pointers SHOULD batch lookups and apply negative caching with a distinct unverified/indeterminate UI state so missing or invalid pointers do not cause repeated relay query storms. Checking `MAX_GRANT_BYTES`, `MAX_OA_CHAIN_BYTES`, `MAX_DELEGATION_DEPTH`, and fast `SHA-256` event/key hashes before running post-quantum signature verification bounds CPU and memory work.

### Out-of-scope companion areas

Three adjacent items sit outside core NIP-OA v2: (1) companion amendments to `NIP-FA` (for `kind:4610` enrollment payloads) and `NIP-GS` (`v=2` offline Git signature envelopes); (2) post-quantum KEM encryption updates for protocols such as `NIP-AO` (`kind:24200` observer telemetry) that currently use `secp256k1` NIP-44 ECDH against an owner pubkey; and (3) external OAuth and tool-credential isolation in hosted agent platforms, which MUST NOT convert a personal agent in place into a shared corporate or multi-user agent.

NIP-OA v2
=========

Extensible, Post-Quantum Owner Attestation and Agent Grants
-----------------------------------------------------------

`draft` `optional`

**Protocol dependencies:** NIP-01, NIP-09, NIP-11, NIP-40, NIP-42, NIP-43, NIP-98, NIP-OA (v1), NIP-AA, NIP-PQ (draft), and optionally NIP-IA, NIP-FI, and NIP-FA.

## Abstract

NIP-OA v2 replaces the inline signature in NIP-OA v1's 4-element `auth` tag with a stored **Agent Grant event (`kind:4610`)**, a **Grant Revocation event (`kind:4611`)**, and a short \~160-byte **`["auth", "v2", "<root_issuer>", "<grant_id>", "<aud>"]`** pointer tag carried on agent events.

Instead of pasting an owner's full cryptographic signature onto every chat message an agent sends, the owner publishes one signed `kind:4610` grant event and the agent points to that event's hash (`grant_id`). Verifiers fetch and check the grant once, then cache the result by `grant_id`. Moving the signature onto a standard Nostr event lets grants use classical `NIP-01` (`v0`) or post-quantum `NIP-PQ` (`v1`) signatures without bloating chat messages, gives every grant a stable ID for immediate revocation and bounded child-agent delegation, scopes each grant to an explicit relay audience and purpose list, and separates *who an agent acts for* from *authority to command agents or impersonate the owner*.

## Motivation and design rationale

In NIP-OA v1 (`["auth", "<owner-pubkey>", "<conditions>", "<sig-hex>"]`), the `auth` tag on a message is the entire credential: the owner signs a short string naming the agent's key and optional `kind=` or `created_at` bounds, and the agent copies that full signature onto every event it publishes. There is no separate record of the authorization and no identifier for it. As agents began operating under post-quantum signatures (`NIP-PQ`), enterprise federated identity (`NIP-FI`), and multi-agent delegation, five limitations in that inline design became clear.

First, putting the signature inline on every message locks NIP-OA v1 to small 64-byte `secp256k1` Schnorr signatures. Under `NIP-PQ`, a single `ML-DSA-65` (`0x01`) or hybrid `secp256k1+ML-DSA-65` (`0x02`) signature witness is roughly 7 KB on the wire, and future hash-based or multi-party `NIP-PQ` suites are larger still. Repeating multi-kilobyte signatures inside every chat message would inflate routine traffic for no security gain, whereas signing a single `kind:4610` event once keeps the `auth` tag on every chat message at \~160 bytes regardless of signature algorithm.

Second, because a v1 tag has no identifier, an owner who hands one out—especially with empty conditions (`""`), as existing desktop runtimes do—cannot unilaterally revoke it early and cannot distinguish a leaf agent from an orchestrator allowed to spawn child agents. Revoking a compromised v1 credential requires waiting for a `created_at<` bound to expire, applying a relay-local denylist, or removing the owner's own relay membership, and adding recursive delegation lookup to existing v1 tags would silently expand authority that owners never meant to grant. Giving each v2 grant its own `grant_id = event.id` enables immediate per-grant (and subtree) revocation via `kind:4611`, as well as explicit `parent_grant` chains with a countdown depth budget (`max_delegation_depth`).

Third, a v1 tag says nothing about *where* it is valid or *what* it is for, and its `&`-joined `kind=` clauses cannot allow more than one event kind at once (`kind=1&kind=9` matches nothing). A v1 tag created only to show an ownership badge on one relay can be replayed to log into another relay via `NIP-AA`. Version 2 binds every grant to a target community URL (`aud`), an explicit list of uses (`"admission"`, `"provenance"`), a multi-kind allowlist (`[0, 1, 9]`, or `[]` for read-only login), and fail-closed `critical_extensions` for future restrictions such as Git repository or tool boundaries.

Fourth, NIP-OA v1 left an ambiguity that led client and harness code to treat a valid NIP-OA tag—either on an incoming event or on a sender's `kind:0` profile—as permission to command running agents, approve canvas instructions, or pass repository checks. In an enterprise community enforcing `NIP-FI`, someone who obtains a user's classical private key (through theft or a future elliptic-curve break) can sign an offline v1 tag for their own key and command the victim's agents under the attacker's own valid `NIP-FI` login, without the victim ever authenticating that delegation through `NIP-FI`. Version 2 draws a hard line: a grant never gives its subject the issuer's authority and never authorizes anyone to instruct an agent, and in `NIP-FI` communities legacy v1 tags are rejected outright while v2 grant enrollment is tied to an authenticated `NIP-FI` principal session.

Fifth, v1's fixed `<owner-pubkey>` slot leaves no extension hook for future ownership models such as multi-member teams where the relay is untrusted. Rather than forcing future group designs to share a team private key over static-`secp256k1` NIP-44 or invent a separate tag format, NIP-OA v2 defines a pluggable `issuer_profile` contract: core NIP-OA v2 ships complete with `issuer_profile = "key"`, and future companion specifications can register new profiles without changing `kind:4610`, `kind:4611`, or the 5-element `auth` tag.

## Definitions

The key words "MUST", "MUST NOT", "REQUIRED", "SHALL", "SHALL NOT", "SHOULD", "SHOULD NOT", "RECOMMENDED", "MAY", and "OPTIONAL" in this document are to be interpreted as described in RFC 2119.

This specification inherits **`v0` event**, **`v1` event**, **`base64url`**, **`is_off_secp256k1(b)`**, and **`suite_id`** from `NIP-PQ`.

- **Grant (`kind:4610`)**: An immutable, signed Nostr event (`v0` or `v1`) in which an issuer authorizes an agent key (`subject`) for specific purposes and constraints. Its identifier is `grant_id = event.id`.
- **Issuer (`issuer`)**: The 32-byte identifier of the principal the agent represents. Under `issuer_profile = "key"`, `issuer` is the `pubkey` that signed the grant. Under future extension profiles, `issuer` is a profile-defined 32-byte off-curve identifier while `grant.pubkey` is the key authorized by that profile to mint grants.
- **Subject (`subject`)**: The 32-byte Nostr pubkey (`v0` or `v1`) of the agent receiving the grant.
- **Audience (`aud`)**: Either a canonical community `https://host[:port]` URI formed under `NIP-FA`'s canonical relay-authority mapping (lowercase `https://` scheme, lowercase ASCII A-label DNS host with no trailing dot, dotted-decimal IPv4, or bracketed RFC 5952 IPv6 literal, default port omitted, and no path, query, fragment, or trailing slash—matching `NIP-FI` and `NIP-FA`) or `"*"` for public, relay-agnostic agents.
- **Purposes (`purposes`)**: A non-empty set of permitted uses for the grant. Core values are `"admission"` (`NIP-AA` virtual relay login) and `"provenance"` (displaying who the agent acts for). Authority to command an agent or act as the owner is never a NIP-OA purpose.
- **Lineage chain**: An ordered chain of grants `[G_0, G_1, ..., G_d]` of depth `0 <= d <= MAX_DELEGATION_DEPTH` (where `MAX_DELEGATION_DEPTH = 4`), in which `G_0` is the root grant (`parent_grant == null`) and each child grant `G_i` (`i >= 1`) sets `parent_grant = G_{i-1}.id` and is signed by the parent's subject key (`G_{i-1}.subject`).
- **Critical extension**: A policy entry in `critical_extensions` that a verifier MUST understand and enforce; any unrecognized key causes verification to fail closed.
- **Issuer profile (`issuer_profile`)**: A named rule set telling verifiers how to check who may mint grants for `issuer`, who may revoke them, and whether `issuer` counts as an active relay member.

## Grant and revocation events

### Agent grant (`kind:4610`)

A grant is a regular (immutable, non-replaceable) `kind:4610` event signed under `NIP-01` (`v0`) or `NIP-PQ` (`v1`). It carries `["v", "2"]` plus only the single-letter NIP-01 lookup tags (`p`, `P`, `e`) that unmodified relays index, avoiding redundant unindexed tags:

- `["v", "2"]` (REQUIRED, exactly one): Protocol version.
- `["p", "<64-char lowercase hex subject>"]` (REQUIRED, exactly one): Agent pubkey receiving the grant (`#p` filter).
- `["P", "<64-char lowercase hex issuer>"]` (REQUIRED, exactly one): Logical owner identifier (`#P` filter). For `issuer_profile = "key"`, this MUST equal `event.pubkey`.
- `["e", "<64-char lowercase hex parent_grant_id>", "", "parent"]` (CONDITIONAL): MUST be omitted when `content.parent_grant` is `null`, and MUST appear once when `content.parent_grant` is non-null (`#e` filter for finding child grants).

`kind:4610` and `kind:4611` events MUST NOT carry NIP-40 `expiration` tags; extension profiles MAY define additional profile-specific tags.

`event.content` MUST be a compact UTF-8 JSON object (no whitespace outside strings; shown indented below for readability) containing all eleven top-level fields in exact order:

```json
{
  "version": 2,
  "issuer_profile": "key",
  "issuer": "<64-char lowercase hex issuer>",
  "subject": "<64-char lowercase hex subject>",
  "aud": "https://community.example.com",
  "purposes": ["admission", "provenance"],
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

Field and canonicalization rules:

- **Canonical byte equality**: Every top-level field above is REQUIRED in the exact order shown. `constraints` MUST be either `null` or an object with the three keys `kinds`, `not_before`, and `not_after` in that exact order (using `null` for unset bounds). Keys inside `critical_extensions`, `extensions`, and any nested JSON objects within them MUST be sorted in strictly ascending UTF-8 byte order. After parsing and validating field domains, a verifier MUST re-serialize the parsed value as compact UTF-8 JSON (minimal RFC 8259 string escaping, canonical base-10 integers, no whitespace) and reject the grant unless the re-serialized bytes match `event.content` byte-for-byte. This single check enforces field order, rejects unknown fields, duplicate keys, and non-integer numbers (`2.0`, `1e0`) using ordinary JSON parsers.
- **`version`**: MUST be `2`.
- **Tag agreement**: `issuer`, `subject`, and `parent_grant` MUST match the `P`, `p`, and conditional `e` tags with exact tag counts.
- **`subject`**: MUST differ from both `issuer` and `event.pubkey` (no self-attestation).
- **`purposes`**: Non-empty array of unique lowercase ASCII strings sorted in strictly ascending ASCII order. Verifiers MUST NOT treat future purpose strings as implying `"admission"` or `"provenance"`.
- **`max_delegation_depth`**: Integer in `0..=4` (`MAX_DELEGATION_DEPTH`). A value of `0` prohibits issuing child grants.
- **`constraints`**: Either `null` (no event constraints) or `{ "kinds", "not_before", "not_after" }`:
  - `kinds`: Either `null` (all event kinds allowed) or an array of unique integers in `0..=65535` sorted in strictly ascending order. An empty array `[]` permits zero published event kinds (for example, a read-only `"admission"` agent).
  - `not_before` / `not_after`: Either `null` or integers in `0..=4294967295`. When set, authorized events MUST satisfy `not_before <= event.created_at < not_after` (requiring `not_before < not_after` when both are non-null).
- **`critical_extensions` / `extensions`**: JSON objects (`{}` when empty). Any unrecognized key or failed check in `critical_extensions` MUST reject the grant; unrecognized keys in `extensions` MUST be ignored and MUST NOT weaken any check.

### Grant revocation (`kind:4611`)

An authorized revoker permanently cancels a grant by publishing an immutable `kind:4611` event:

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

A `kind:4611` event **directly revokes** grant `G` if and only if:

1. Its `id` and `sig` verify under `NIP-01` (`v0`) or `NIP-PQ` (`v1`), carry no NIP-40 `expiration` tag, and use a `v1` signature whenever community or profile policy sets `pq_only`.
2. Its tags contain exactly one `["v", "2"]` tag, one `e` tag equal to `["e", G.id, "", "revoke"]`, and one `p` tag equal to `["p", G.subject]`.
3. `revocation.pubkey` is currently authorized to revoke `G` under `G.issuer_profile`, or is currently authorized under `G_j.issuer_profile` to revoke an ancestor grant `G_j` of `G` (walking `parent_grant` up to `MAX_DELEGATION_DEPTH` hops). Under `"key"`, this means `revocation.pubkey` equals `G.pubkey` (or `G_j.pubkey`).

**Subtree invalidity, lazy retention, and historical events:**

- **Subtree invalidity:** Because chain verification checks every grant `G_0 ... G_d` individually, directly revoking any ancestor `G_j` (`["e", G_j.id, "", "revoke"]`, `["p", G_j.subject]`) automatically invalidates every descendant chain passing through `G_j`.
- **Retaining revocations for unseen grants:** Relays MUST store signature-verified, well-formed `kind:4611` events even if the target `grant_id` has not yet been seen (for example, when `G` was previously delivered only via `oa_chain`), evaluating condition 3 once `G` is resolved, and MUST retain `kind:4611` events for at least the retention lifetime of `kind:4610` grants.
- **Verification and stored history:** Unlike natural `not_after` expiry (where historical events with `not_before <= E.created_at < not_after` still verify for `"provenance"`), once `G` (or an ancestor) is revoked, `G` fails verification everywhere—blocking new `NIP-AA` logins, active sessions, scheduled-send releases, newly ingested events, and active provenance badges. Revocation does not delete or rewrite historical events that a relay already accepted before `kind:4611` arrived; those remain valid NIP-01 events authored by `event.pubkey`. Re-authorizing the agent requires a new `kind:4610` grant (`new grant_id`).
- **Immutability:** Supporting relays MUST reject or ignore NIP-09 (`kind:5`) deletion requests targeting `kind:4610`, `kind:4611`, and any registered `issuer_profile` state kinds, and SHOULD exclude `kind:4610` JSON payloads from NIP-50 chat search indexes.

## Compact `auth` tag and grant delivery

Agents reference a NIP-OA v2 grant on their events using a 5-element `auth` tag:

```json
["auth", "v2", "<64-char lowercase hex root_issuer>", "<64-char lowercase hex grant_id>", "<aud>"]
```

An event MAY carry zero or one `auth` tag; if more than one `auth` tag is present, verifiers MUST treat the event as having no valid `auth` tag. Verifiers distinguish v1 and v2 by element count and `tag[1]`:

- **4 elements (`["auth", "<owner-hex>", "<conditions>", "<sig-hex>"]`):** Legacy NIP-OA v1, checked under NIP-OA v1 rules where still permitted, with implicit delegation depth `0`. **v1 downgrade latch:** Once a verifier has observed *any* authentic `kind:4610` grant for `(issuer, subject)` (passing steps 1–4 of the single-grant check, even if already expired or revoked), it MUST permanently reject legacy 4-element v1 tags for `(owner == issuer, agent == subject)`. A v1 tag MUST NOT act as `parent_grant` for any v2 grant.
- **5 elements with `tag[1] == "v2"`:** NIP-OA v2, where `tag[2]` is `G_0.issuer`, `tag[3]` is leaf `G_d.id`, and `tag[4]` is `G_d.aud`.
- Any other `auth` tag format is invalid and MUST be rejected.

Relays store `kind:4610` grants and `kind:4611` revocations as queryable events (`ids`, `#p`, `#P`, `#e`) rather than embedding grant payloads inside profiles. Agents SHOULD attach the 5-element `["auth", "v2", ...]` pointer tag to their `kind:0` profile event (and include `0` in `constraints.kinds`) so profile directories, UI badges, and external services such as webhook gateways can resolve `grant_id` and its live revocation state.

Owners SHOULD publish `kind:4610` to the target relay when creating the agent so `grant_id` is already stored before the agent connects. HTTP clients authenticating with `NIP-98` (`kind:27235`) or Blossom (`kind:24242`) can then pass the \~160-byte v2 `auth` tag either inside the signed auth event or in a single `x-auth-tag` HTTP header (rejecting repeated `x-auth-tag` headers).

When an agent connects over `NIP-42` (`kind:22242`) to a verifier that may not yet hold its grant chain, it MAY attach at most one `["oa_chain", "<base64url(UTF-8 JSON)>"]` tag whose decoded UTF-8 JSON is `{"grants": [G_0, ..., G_d], "profile_proof": <optional profile object or null>}` and does not exceed `MAX_OA_CHAIN_BYTES` (`65536` decoded bytes RECOMMENDED, fitting within `max_message_length = 131072` after `base64url` encoding). For `"key"`, `profile_proof` is omitted or `null`. `oa_chain` is strictly a transport cache-fill: verifiers validate every grant in `oa_chain` identically to stored grants (and relays SHOULD persist verified grants locally), MUST check stored `kind:4611` revocations for every grant in the chain, and MUST NOT treat in-band delivery as bypassing `NIP-FI` grant enrollment. Offline protocols without relay access (such as `NIP-GS` Git commit signing) require a companion `NIP-GS` `v=2` envelope specification with its own size budget to bundle `[G_0, ..., G_d]`.

## Verification, delegation chains, and `NIP-AA` updates

Let `MAX_DELEGATION_DEPTH = 4` be the protocol-wide maximum delegation depth and `MAX_GRANT_BYTES = 65536` be the maximum serialized byte size of a single `kind:4610` event.

Each registered `issuer_profile` supplies three checks to the core verifier:

1. `verify_grant_authority(G)` — confirms `G.pubkey` was authorized to mint `G` for `G.issuer` and returns a handle to any live profile state that can later invalidate `G`;
2. `verify_revocation_authority(G, R)` — confirms `kind:4611` event `R` is authorized under current profile state to revoke `G`; and
3. `is_owner_active_member(G, member_store)` — confirms `G.issuer` counts as an active relay member for `NIP-AA` login.

### Checking a single grant `G`

1. Confirm `G.kind == 4610`, serialized event size `<= MAX_GRANT_BYTES`, no NIP-40 `expiration` tag, and valid `id` and `sig` under `NIP-01` (`v0`) or `NIP-PQ` (`v1`). If policy requires `pq_only`, require both `G` and `G.subject` to use `NIP-PQ` `v1` keys.
2. Parse `G.content` and verify canonical byte-for-byte re-serialization, `version == 2`, exact tag counts and tag-to-JSON equality, valid `aud` syntax, `subject != issuer`, `subject != G.pubkey`, and `0 <= max_delegation_depth <= 4`.
3. Check every entry in `G.critical_extensions`, failing immediately on any unknown key or failed check.
4. Run `verify_grant_authority(G)` for `G.issuer_profile` (under `"key"`, confirm `G.pubkey == G.issuer`; reject unsupported profiles).
5. Confirm `G` has not been directly revoked by a valid `kind:4611` event or invalidated by profile state.

### Checking a delegation chain `[G_0, ..., G_d]` on an event `E`

A verifier checks `E` against a configured `expected_aud` (the verifier's canonical `https://host[:port]` community URI, or `null` only in relay-agnostic contexts) and a required `purpose` (`"admission"` or `"provenance"`):

1. Verify `E`'s own Nostr `id` and `sig` before inspecting its `auth` tag (requiring a `v1` signature on `E` when `pq_only` is active).
2. Confirm `0 <= d <= 4`, all `d + 2` identifiers in `[G_0.issuer, G_0.subject, G_1.subject, ..., G_d.subject]` are pairwise distinct (no cycles), `G_0.parent_grant == null`, `G_0.issuer == E.auth.root_issuer`, `G_d.id == E.auth.grant_id`, `G_d.subject == E.pubkey`, and `G_d.aud == E.auth.aud`.
3. Run the single-grant check above on each grant `G_0 ... G_d` (which rejects the chain if any ancestor `G_j` is revoked).
4. For every parent-to-child link `(G_{i-1}, G_i)` (`1 <= i <= d`), confirm monotonic narrowing:
   - `G_i.parent_grant == G_{i-1}.id` (v1 tags can never be parents);
   - `G_i.issuer_profile == "key"` and `G_i.pubkey == G_{i-1}.subject` (unless an extension profile explicitly defines sub-delegation);
   - `G_{i-1}.max_delegation_depth > 0` and `G_i.max_delegation_depth < G_{i-1}.max_delegation_depth`;
   - `G_i.aud` equals `G_{i-1}.aud`, or narrows `G_{i-1}.aud == "*"` to a specific `https://host[:port]` URI;
   - `G_i.purposes` is a subset of `G_{i-1}.purposes`;
   - if `G_{i-1}.constraints` is non-null, `G_i.constraints` is non-null: if `G_{i-1}.constraints.kinds` is non-null, `G_i.constraints.kinds` is non-null and a subset of it; if `G_{i-1}` sets `not_before`, `G_i` sets `not_before >= G_{i-1}.not_before`; and if `G_{i-1}` sets `not_after`, `G_i` sets `not_after <= G_{i-1}.not_after`.
5. Confirm `G_d.aud` matches `expected_aud` (or `G_d.aud == "*"` when wildcard audiences are permitted), `purpose` is in `G_d.purposes`, `E.created_at` satisfies `[G_d.not_before, G_d.not_after)`, and **every** critical extension declared in any grant `G_0 ... G_d` succeeds. When checking `"provenance"`, `E.kind` MUST also be permitted by `G_d.constraints.kinds`.

Clients displaying provenance for a delegated agent MUST show `E.pubkey` as the event author while distinguishing the root owner (`G_0.issuer`) from intermediate delegates (`G_0.subject ... G_{d-1}.subject`).

### `NIP-AA` relay admission rules for v2 grants

When a client authenticates using a NIP-OA v2 grant, the following rules supersede `NIP-AA`'s optional per-event kind checking and connection-lifetime rules:

- Having `"admission"` in `purposes` authorizes the `NIP-42` (`kind:22242`), `NIP-98` (`kind:27235`), or Blossom (`kind:24242`) authentication proof itself even if those kinds are omitted from `constraints.kinds`, provided `created_at` satisfies both the relay's freshness window and `[G_d.not_before, G_d.not_after)`, `is_owner_active_member(G_0, member_store)` succeeds, and `G_0.issuer` is not itself pinned on the relay as an owned agent key (relays MUST likewise reject root `kind:4610` publication by any key pinned as an owned agent, preventing a leaf agent with `max_delegation_depth == 0` from minting a fresh root grant).
- Once admitted, the relay MUST enforce `G_d.constraints.kinds`, `[G_d.not_before, G_d.not_after)`, and all chain critical extensions on every `EVENT` published by that virtual-member `agent_pubkey`—except that when `G_d.max_delegation_depth > 0`, `agent_pubkey` MAY also publish child `kind:4610` grants (`parent_grant == G_d.id`) and `kind:4611` revocations of grants it issued without listing `4610` or `4611` in `constraints.kinds`.
- Virtual membership is scoped to `agent_pubkey` (never inheriting the owner's private channels or admin roles). Relays MUST track every key in `[G_0.issuer, G_0.subject, ..., G_d.subject]` and immediately revoke `agent_pubkey`'s virtual membership when `G_d.not_after` passes or any grant or key in the chain is revoked, banned, or removed from membership (closing the WebSocket if no other authenticated pubkey remains on the connection).
- On `agent_pubkey`'s first authenticated login, the relay MUST pin `(agent_pubkey -> root_issuer)` as its recorded owner for quota aggregation, push and membership checks, owner-over-agent channel/message/archival management, and scheduled-send release checks (which MUST re-verify live `kind:4611` and profile revocation at release time). Renewals under a new `grant_id` with the **same** `root_issuer` are permitted; claims naming a different `root_issuer` MUST be rejected. Relays MUST NOT pin `agent_pubkey` from an unauthenticated `kind:4610` upload alone.

## Ownership versus authorization and `NIP-FI`

### NIP-OA never elevates subject or sender authority

A valid NIP-OA credential (`v1` or `v2`) proves who an agent represents (`provenance`) and whether a relay may admit it (`admission`). It MUST NOT give the `subject` (or any sender carrying an `auth` tag on an event or `kind:0` profile) the `issuer`'s authority, and MUST NOT authorize anyone to instruct an agent (`respond_to`), trigger a relay workflow as the owner, approve canvas or template instructions, or pass tool and repository permission checks.

Conversely, **owner-over-agent** management actions (where an owner manages their own agent's channel membership, edits or deletes its messages, or archives a retired agent under `NIP-IA`) MUST require **subject-acknowledged ownership**: either the relay's `(agent_pubkey -> root_issuer)` pin recorded when `agent_pubkey` authenticated, or a `subject`-signed event (such as `kind:0` or `kind:22242`) referencing an authentic grant chain `[G_0, ..., G_d]` rooted at `root_issuer` (including one later expired or revoked, so owners can still archive retired or revoked bots). A unilateral `kind:4610` event that `subject` has never referenced or authenticated with MUST NOT be accepted as proof that `issuer` owns `subject`.

When an agent harness decides whether an incoming event `E` may instruct agent `A`, it MUST check the key that actually triggered the request (`E.pubkey` on a direct message, or the relay-verified workflow creator key on a relay workflow—never an owner extracted from a NIP-OA tag) directly against `A`'s `respond_to` policy:

- **`owner-only`**: triggering key equals `configured_owner_pubkey`.
- **`allowlist`**: triggering key is in `A`'s explicit pubkey allowlist (or an owner-signed updatable allowlist for dynamically spawned sibling orchestrators).
- **`channel-members` (relay-trusted bots)**: triggering key is on the latest relay-signed `kind:39002` member list for the configured control channel.

### Enterprise login binding (`NIP-FI` and `NIP-FA`)

Enabling `NIP-OA v2` enforcement on a `NIP-FI` community requires deploying the companion `NIP-FA` v2 amendment (because `NIP-FA` v1 `/v1/nip-fi/agent-grant` accepts only 4-element v1 tags). Once active:

1. **Reject v1 tags and wildcard audiences:** Relays and harnesses MUST reject legacy 4-element NIP-OA v1 `auth` tags altogether (including for passive owner recording), reject `aud = "*"` v2 grants, and require `grant.aud` to equal the community's `https://host[:port]` `NIP-FI` audience URI.
2. **Enrolled grants:** A `kind:4610` grant becomes an *enrolled grant* on a `NIP-FI` relay only when published over an active `NIP-FI`-authenticated session for `grant.pubkey` and stored by the relay. Root grants (`parent_grant == null`) require a human/principal `NIP-FI` assertion (`typ == "nip-fi+jwt"`, or an authorized resource-owner `at+jwt`—never `nip-fi-agent+jwt`); child grants (`parent_grant != null`) may be published over the parent agent's active `NIP-FI` session when the parent's enrolled grant has `max_delegation_depth > 0`.
3. **Token-path grant enforcement and `root_issuer` alignment:** Every `nip-fi-agent+jwt` issued for a NIP-OA v2 agent (including delegated child agents `d >= 1`) MUST set `nostr_owner_pubkey == G_0.issuer` (`root_issuer`), matching the relay's `(agent_pubkey -> root_issuer)` pin. On `NIP-42` or protected HTTP requests carrying `nip-fi-agent+jwt`, the agent identifies its enrolled leaf `grant_id` via its v2 `auth` tag (`E.auth` or `x-auth-tag`), and the relay MUST verify the enrolled lineage `[G_0, ..., G_d]` and enforce its `constraints`, `critical_extensions`, and `kind:4611` revocations rather than bypassing grant checks when `token_owner` is present. The companion `NIP-FA` amendment widens `/v1/nip-fi/agent-grant`'s body limit for `NIP-PQ` `kind:4610` payloads, supports parent `agent_grant` sub-delegation, allows re-enrollment under a new `grant_id`, and pairs `/v1/nip-fi/agent-revoke` with `kind:4611`.
4. **Disconnect cascades across chains:** When an identity issuer calls `/api/nip-fi/disconnect` for `(iss, target_pubkey)`, the relay MUST close live sessions and fence pending deferred actions whenever `target_pubkey` matches the agent itself, `nostr_owner_pubkey`, or any key in `[G_0.issuer, G_0.subject, ..., G_d.subject]`.

## Built-in `"key"` profile and extensibility

NIP-OA v2 evolves along three independent hooks: `NIP-PQ` signature suites work automatically on `kind:4610` and `kind:4611`, mandatory capability restrictions plug into `critical_extensions`, and ownership models register an `issuer_profile`.

Core NIP-OA v2 defines `issuer_profile = "key"`:

- `verify_grant_authority(G)` holds when `G.issuer == G.pubkey`;
- `verify_revocation_authority(G, R)` holds when `R.pubkey == G.pubkey`; and
- `is_owner_active_member(G, member_store)` holds when `G.issuer` is an active NIP-43 relay member.

`"key"` covers personal agents (signed by a user's `v0` or `NIP-PQ` `v1` key with an `owner-only` or `allowlist` harness policy) and relay-trusted corporate bots (signed by a dedicated corporate or relay signing key—`NIP-PQ` `v1` RECOMMENDED, kept separate from symmetric invite-HMAC secrets—with a `channel-members` policy over a relay-signed `kind:39002` admin channel). Future companion profiles (such as relay-untrusted multi-member teams) register a new `issuer_profile` name and specify those three checks, any `profile_proof` schema, owner-over-agent principal checks, and relay submitter rules for multi-signer events.

## Protocol interoperability and NIP-11 advertisement

Until assigned an upstream NIP number, supporting relays advertise `"nip-oa-v2"` in NIP-11 `supported_extensions`, list supported `issuer_profile` names in `oa_v2_profiles`, and allowlist `kind:4610` and `kind:4611`:

```json
{
  "supported_nips": [1, 11, 42],
  "supported_extensions": ["nip-pq", "nip-oa-v2"],
  "limitation": {
    "max_message_length": 131072
  },
  "v1_suites": [1, 2],
  "oa_v2_profiles": ["key"]
}
```

Relays MUST serve `sig` strings verbatim on `kind:4610` and `kind:4611` (and MAY use `NIP-PQ` witness normalization on disk).

**Deployment ordering:** Generic NIP-01 software ignores 5-element `["auth", "v2", ...]` tags, **but** strict NIP-OA v1 verifiers reject any `auth` tag whose element count is not 4. Relays, webhook gateways, and verifiers MUST deploy `"nip-oa-v2"` support first, and agents MUST emit 5-element v2 `auth` tags only toward relays advertising `"nip-oa-v2"` in NIP-11.

## Security considerations and limitations

### Agent-chosen `created_at` versus wall-clock time

`not_before` and `not_after` check `event.created_at`, which is chosen by the event signer. A compromised agent key can backdate `created_at` into an expired window. Relays and harnesses requiring real-time expiry MUST also enforce receipt-time clock skew (`|now - event.created_at| <= max_skew`) and terminate virtual membership when `not_after` passes.

### Post-quantum migration and single-relay withholding

Non-`NIP-FI` relays MAY accept `v0` grants and 4-element v1 tags alongside `NIP-PQ` `v1` grants during migration, then disable v1 and require `pq_only` (`v1` keys on grants, revocations, subjects, and operator commands) once clients migrate. Because no signature scheme prevents a single malicious relay from withholding a newly published `kind:4611` revocation, deployments that do not trust their primary relay for timely revocation MUST pair short fail-closed `not_after` grant lifetimes with an independent revocation check path (such as a secondary witness relay).

### Caching verified chains and privacy considerations

Because `kind:4610` events are immutable, verifiers SHOULD cache validated chains by `grant_id`, retaining all ancestor IDs `[G_0.id, ..., G_d.id]`, chain keys, and `G_0`'s live `issuer_profile` handle so ancestor revocations and profile state are re-checked on every hit. Clients SHOULD batch unknown `grant_id` lookups and apply negative caching with an unverified UI state to avoid query storms, and verifiers SHOULD check `MAX_GRANT_BYTES`, `MAX_OA_CHAIN_BYTES`, `MAX_DELEGATION_DEPTH`, and fast `SHA-256` digests before running post-quantum signature verification.

Storing `kind:4610` and `kind:4611` as `#P`- and `#p`-queryable events lets anyone allowed to query those kinds enumerate an owner's agents—unlike `NIP-AA` v1, where an `auth` tag on `NIP-42` `AUTH` disclosed the link only to the relay. Closed relays enforcing `NIP-43` membership SHOULD restrict `kind:4610` and `kind:4611` queries to authenticated members, and agents on public relays that wish to hide owner linkage SHOULD use explicit membership enrollment rather than NIP-OA.

### Out-of-scope companion areas

Companion specifications cover: (1) `NIP-FA` v2 (`kind:4610` enrollment payloads) and `NIP-GS` `v=2` (offline Git commit signature envelopes); (2) post-quantum KEM encryption updates for `NIP-AO` (`kind:24200` observer telemetry, which currently uses `secp256k1` NIP-44 ECDH); and (3) external OAuth and tool-credential isolation in hosted agent platforms, which MUST NOT convert a personal agent in place into a shared corporate or multi-user agent.

## Test vectors

The vectors below use NIP-OA v1's test keys (`owner_secret = 0x01`, `agent_secret = 0x02`) and deterministic BIP-340 Schnorr signing with 32 zero `aux` bytes (verifiers MUST accept any valid BIP-340 or `NIP-PQ` signature):

```text
owner_pubkey = 79be667ef9dcbbac55a06295ce870b07029bfcdb2dce28d959f2815b16f81798
agent_pubkey = c6047f9441ed7d6d3045406e95c07cd85c778e4b8cef3ca7abac09b95c709ee5
```

### Valid `kind:4610` grant, attested `kind:1` event, and `kind:4611` revocation

```json
{
  "id": "b9ab81353d9cb52ec7efb835c7d58992291c559d529d3c0e77df390ad1f4b448",
  "pubkey": "79be667ef9dcbbac55a06295ce870b07029bfcdb2dce28d959f2815b16f81798",
  "created_at": 1796800000,
  "kind": 4610,
  "tags": [
    ["v", "2"],
    ["p", "c6047f9441ed7d6d3045406e95c07cd85c778e4b8cef3ca7abac09b95c709ee5"],
    ["P", "79be667ef9dcbbac55a06295ce870b07029bfcdb2dce28d959f2815b16f81798"]
  ],
  "content": "{\"version\":2,\"issuer_profile\":\"key\",\"issuer\":\"79be667ef9dcbbac55a06295ce870b07029bfcdb2dce28d959f2815b16f81798\",\"subject\":\"c6047f9441ed7d6d3045406e95c07cd85c778e4b8cef3ca7abac09b95c709ee5\",\"aud\":\"https://community.example.com\",\"purposes\":[\"admission\",\"provenance\"],\"parent_grant\":null,\"max_delegation_depth\":0,\"constraints\":{\"kinds\":[0,1,9],\"not_before\":1796800000,\"not_after\":1799392000},\"critical_extensions\":{},\"extensions\":{}}",
  "sig": "e14554587c6ac3d4685be05770460a14dc7c21e098d8f7d4c3c6978a6e09388a65c9c2ebb3e443c6340fa9acd54649affae9a8f84fff3bbb9cc8a6f95438d887"
}
```

```json
{
  "id": "097e1f0d656898b6ac91ee9b1d1e572137e0396839ba4c9df5e9c192c6fd1b5e",
  "pubkey": "c6047f9441ed7d6d3045406e95c07cd85c778e4b8cef3ca7abac09b95c709ee5",
  "created_at": 1796800100,
  "kind": 1,
  "tags": [
    [
      "auth",
      "v2",
      "79be667ef9dcbbac55a06295ce870b07029bfcdb2dce28d959f2815b16f81798",
      "b9ab81353d9cb52ec7efb835c7d58992291c559d529d3c0e77df390ad1f4b448",
      "https://community.example.com"
    ]
  ],
  "content": "owner-attested agent event",
  "sig": "e0bcaeb72c58e37ef00e451f0b2ff56672a87ca8bfb4542cd5ec39aab7e784c53cf58bc2000fcca55538304bf08f35827b6b96351dc67c26352fefec6126c9f5"
}
```

```json
{
  "id": "c2e12fa27650db7fc903a2037fa1a225dd56ac57f23fd09f4a817706deb4f9d1",
  "pubkey": "79be667ef9dcbbac55a06295ce870b07029bfcdb2dce28d959f2815b16f81798",
  "created_at": 1796800200,
  "kind": 4611,
  "tags": [
    ["v", "2"],
    ["e", "b9ab81353d9cb52ec7efb835c7d58992291c559d529d3c0e77df390ad1f4b448", "", "revoke"],
    ["p", "c6047f9441ed7d6d3045406e95c07cd85c778e4b8cef3ca7abac09b95c709ee5"]
  ],
  "content": "agent key rotated",
  "sig": "31a6b5da63038a434ab8c5366b65b5a8baabcac4bfc8e5912750384c6394af7518172f78e08885f8842ef889bfb5bc8643bdabd3c00ad366bad0c63e4042c13e"
}
```

### Required negative cases

Verifiers MUST reject each of the following:

- A `kind:4610` grant whose `content` has whitespace outside strings, reordered or omitted keys, duplicate keys, unknown keys, non-integer numbers (`2.0`), or unsorted `purposes` / `kinds` / extension keys.
- A `kind:4610` grant where `subject == issuer` or `subject == pubkey`, or carrying a NIP-40 `expiration` tag.
- A child `kind:4610` grant where the parent has `max_delegation_depth == 0`, `child.max_delegation_depth >= parent.max_delegation_depth`, or `child` widens `aud`, `purposes`, `kinds`, `not_before`, or `not_after`.
- A `kind:4610` grant with any unrecognized key in `critical_extensions`.
- An event referencing the `kind:4610` grant above after the `kind:4611` revocation above is known, or a legacy 4-element NIP-OA v1 tag for `(owner_pubkey, agent_pubkey)` presented after the `kind:4610` grant above has been observed.

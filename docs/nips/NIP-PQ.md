NIP-PQ
======

Post-Quantum Event Signatures
-----------------------------

`draft` `optional`

## Abstract

This NIP extends NIP-01 with post-quantum and hybrid digital signatures while preserving NIP-01's 32-byte `pubkey` format, event `id` calculation, tags, filters, and NIP-19 `npub` encoding. Post-quantum public keys are represented by 32-byte `SHA-256` commitments chosen to lie outside the `secp256k1` curve, separating post-quantum identities from classical BIP-340 keys without changing identifier length.

Two initial signature suites are defined:

- `0x01`: `ml-dsa-87` (pure post-quantum signature, FIPS 204)
- `0x02`: `secp256k1+ml-dsa-87` (hybrid BIP-340 Schnorr and FIPS 204 signature)

Migration from existing `secp256k1` identities and post-quantum payload encryption are out of scope and left to separate specifications.

## Motivation and design rationale

NIP-01 relies exclusively on 32-byte `secp256k1` x-only public keys and 64-byte BIP-340 Schnorr signatures. If elliptic-curve discrete logarithms on `secp256k1` become tractable, whether through a cryptographically relevant quantum computer or advances in classical cryptanalysis, an adversary can recover private keys from exposed public keys and forge arbitrary events.

Post-quantum signature schemes require public keys and signatures that are several kilobytes long; an `ML-DSA-87` public key is 2,592 bytes and its signature is 4,627 bytes. Embedding multi-kilobyte public keys directly in `pubkey`, `authors` filters, and `p` or `a` tags would inflate every identity reference across the protocol. Replacing `pubkey` with a compact hash commitment keeps references small, while placing the raw public key alongside the signature inside `sig` preserves NIP-01's stateless verification model.

Using a 32-byte hash as `pubkey`, however, creates a cross-version forgery hazard if classical and post-quantum keys share the same identifier space indiscriminately. In BIP-340, a 32-byte public key encodes the x-coordinate of a point on `secp256k1` ($y^2 = x^3 + 7$ over the prime field $\mathbb{F}_p$, where $p = 2^{256} - 2^{32} - 977$). Roughly half of all 32-byte integers satisfy the curve equation and therefore correspond to valid `secp256k1` public keys. If a post-quantum `pubkey` digest landed on a valid x-coordinate, an attacker capable of breaking `secp256k1` could compute the discrete logarithm for that point, forge a classical NIP-01 event under the victim's 32-byte `pubkey`, and overwrite replaceable events.

One way to separate the two namespaces is to prepend a type byte to `pubkey`, widening it to 33 bytes (66 hexadecimal characters). In an uncoordinated network, however, changing `pubkey` width requires changes far beyond signature verification. Relay storage engines (`strfry`, `nostrdb`), client SDKs (`rust-nostr`, `nostr-tools`), NIP-05 name mappings, zap endpoints, and NIP-19 `npub` decoders hardcode fixed 32-byte arrays and 64-character hex strings, and legacy clients reject 66-character keys in `p` tags and follow lists. An alternative is to keep `pubkey` at 32 bytes and partition the 32-byte space algebraically. Because $-7$ is not a cube modulo $p$, the expression $x^3 + 7$ is never zero modulo $p$. As a result, the $2^{256}$ possible 32-byte sequences split into two disjoint sets of approximately $2^{255}$ elements each: on-curve values for which BIP-340 point decompression (`lift_x`) succeeds, and off-curve values for which `lift_x` fails.

This specification assigns classical NIP-01 keys to the on-curve half and post-quantum commitments to the off-curve half. During key generation, the signer hashes the suite identifier, a 1-byte counter (`nonce`), and the raw public key with `SHA-256`, incrementing `nonce` until `lift_x` fails on the resulting digest. Because each trial lands off-curve with probability roughly $1/2$, key generation requires two hashes on average. Because no `secp256k1` curve point exists at an off-curve x-coordinate, no elliptic-curve private key exists for a post-quantum `pubkey`; every compliant BIP-340 verifier rejects off-curve keys during `lift_x` before evaluating any signature equation. Solana Program Derived Addresses (`find_program_address`) use the same off-curve `SHA-256` and 1-byte counter construction on Ed25519 to ensure that contract-derived 32-byte addresses have no elliptic-curve private key. Preserving 32-byte identifiers and NIP-01's `[0, ...]` event ID formula comes at two explicit costs: `pubkey` collision resistance decreases by 0.5 bits (from 128 bits to 127.5 bits), and verifiers perform one modular exponentiation modulo $p$ per distinct `pubkey`.

## Definitions

The key words "MUST", "MUST NOT", "REQUIRED", "SHALL", "SHALL NOT", "SHOULD", "SHOULD NOT", "RECOMMENDED", "MAY", and "OPTIONAL" in this document are to be interpreted as described in RFC 2119.

- **`v0` event**: A classical NIP-01 event whose `pubkey` is an on-curve 64-character lowercase hex `secp256k1` x-only public key and whose `sig` is a 128-character lowercase hex BIP-340 signature.
- **`v1` event**: An event conforming to this specification, whose `pubkey` is an off-curve 64-character lowercase hex `SHA-256` commitment and whose `sig` is an unpadded `base64url` witness longer than 128 characters.
- **`base64url`**: URL- and filename-safe Base64 encoding without `=` padding characters, as defined in RFC 4648 Section 5, where any unused trailing bits in the final character MUST be zero.

For any 32-byte sequence `b`, let $x$ denote its 256-bit unsigned big-endian integer value and let $p = 2^{256} - 2^{32} - 977$ (`0xfffffffffffffffffffffffffffffffffffffffffffffffffffffffefffffc2f`). This specification defines the predicate `is_off_secp256k1(b)` to return `true` if and only if $x \ge p$ or

$$
(x^3 + 7)^{(p - 1)/2} \bmod p = p - 1
$$

In words, `is_off_secp256k1(b)` holds precisely when `b` does not encode the x-coordinate of any point on `secp256k1` over $\mathbb{F}_p$. This condition is equivalent to BIP-340 `lift_x(b)` failing (for example, `secp256k1_xonly_pubkey_parse` returning `0`).

## Public key commitments

A `v1` `pubkey` is a 32-byte digest encoded on the wire as 64 lowercase hexadecimal characters:

```
pubkey_bytes = SHA-256(DOMAIN_PK || type_byte || nonce || raw_pk)
```

where:

- `DOMAIN_PK` is the 15-byte ASCII string `"nostr:pubkey:v1"` (`6e6f7374723a7075626b65793a7631`).
- `type_byte` is a single unsigned byte identifying the signature suite.
- `nonce` is a single unsigned byte (`0x00`–`0xff`) such that `is_off_secp256k1(pubkey_bytes)` evaluates to `true`.
- `raw_pk` is the canonical public key (or commitment preimage) byte sequence defined for `type_byte`.
- `||` denotes byte concatenation.

Key generators SHOULD select the smallest `nonce` in `0x00..0xff` that satisfies `is_off_secp256k1(pubkey_bytes)` so that a given `(type_byte, raw_pk)` pair maps deterministically to a single `pubkey`. Failure across all 256 byte values occurs with negligible probability ($2^{-256}$). Verifiers MUST check `is_off_secp256k1(pubkey_bytes)` only for the `nonce` carried in `sig` and MUST NOT iterate over `0..nonce-1`.

Outside signature verification—in `p` tags, `a` tags (`<kind>:<pubkey>:<d>`), `authors` filters, `#p` filters, and `#a` filters—relays and clients MUST treat `pubkey` strings as opaque 32-byte (64 lowercase hex) identifiers without invoking `lift_x` or inspecting `type_byte`.

## Signature suites

For `v1` events, `sig` is the unpadded `base64url` encoding of `witness = type_byte || nonce || raw_pk || raw_sig`:

| `type_byte` | Name | Algorithms | `raw_pk` layout (bytes) | `raw_sig` layout (bytes) | Decoded `sig` length | `base64url` `sig` length | Relay support | Client verification |
| :---: | :--- | :--- | :--- | :--- | :---: | :---: | :---: | :---: |
| `0x01` | `ml-dsa-87` | Pure ML-DSA-87 (FIPS 204) | `pk_mldsa87` (2,592) | `sig_mldsa87` (4,627) | 7,221 B | 9,628 chars | REQUIRED | REQUIRED |
| `0x02` | `secp256k1+ml-dsa-87` | BIP-340 Schnorr AND Pure ML-DSA-87 | `pk_secp256k1` (32) \|\| `pk_mldsa87` (2,592) | `sig_secp256k1` (64) \|\| `sig_mldsa87` (4,627) | 7,317 B | 9,756 chars | REQUIRED | REQUIRED |

Relays and clients implementing this NIP MUST verify both `0x01` and `0x02`; which suite a client uses for signing is an implementation choice. Any future NIP introducing an additional `type_byte` MUST define a decoded witness length strictly greater than 96 bytes (`base64url` length greater than 128 characters) so that `len(sig) == 128` versus `len(sig) > 128` distinguishes `v0` and `v1` events unambiguously.

### Cryptographic parameters

- **Suite `0x01` (`ml-dsa-87`):** MUST use Pure ML-DSA-87 as specified in FIPS 204 (not HashML-DSA) over message `M = id_bytes` with context string `ctx = "nostr:event:v1:ml-dsa-87"` (24 ASCII bytes: `6e6f7374723a6576656e743a76313a6d6c2d6473612d3837`).
- **Suite `0x02` (`secp256k1+ml-dsa-87`):** MUST include two component signatures:
  1. A BIP-340 Schnorr signature over `ecc_msg = SHA-256("nostr:event:v1:hybrid-ecc" || id_bytes)`, where `"nostr:event:v1:hybrid-ecc"` is 25 ASCII bytes (`6e6f7374723a6576656e743a76313a6879627269642d656363`) and `id_bytes` is the 32-byte event ID.
  2. A Pure ML-DSA-87 signature (FIPS 204) over message `M = id_bytes` with context string `ctx = "nostr:event:v1:hybrid-pq"` (24 ASCII bytes: `6e6f7374723a6576656e743a76313a6879627269642d7071`).

  Both component signatures MUST verify; failure of either MUST reject the event.

Verifiers MUST enforce full FIPS 204 `sigDecode` validity, including canonical `HintBitUnpack` index ordering and zero padding. Signers SHOULD use FIPS 204 hedged (randomized) signing by default to mitigate physical fault-injection attacks, and verifiers MUST NOT assume deterministic signatures. Hardware security modules and cloud key-management APIs whose raw signing mode omits a `ctx` parameter MAY produce signatures using FIPS 204 Section 6.2 external-`mu` mode over `mu = SHAKE256(SHAKE256(pk_mldsa87, 512) || 0x00 || len(ctx) || ctx || id_bytes, 512)`, which yields a wire-identical Pure ML-DSA-87 signature.

## Event format and encoding

A `v1` event uses the same seven top-level JSON fields as a NIP-01 `v0` event:

```json
{
  "id": "<64 lowercase hex chars>",
  "pubkey": "<64 lowercase hex chars>",
  "created_at": 1796688000,
  "kind": 1,
  "tags": [],
  "content": "hello post-quantum nostr",
  "sig": "<base64url(type_byte || nonce || raw_pk || raw_sig)>"
}
```

### Event ID calculation

Event `id` calculation is identical to NIP-01. The `id` field MUST be the 64-character lowercase hex encoding of `id_bytes = SHA-256(serialized_utf8)`, where `serialized_utf8` is the compact UTF-8 JSON serialization of:

```
[
  0,
  "<64-char lowercase hex pubkey>",
  <created_at as integer>,
  <kind as integer>,
  <tags as array of arrays of strings>,
  "<content as string>"
]
```

Because on-curve `v0` pubkeys and off-curve `v1` pubkeys are disjoint sets, no valid `v0` serialization array can collide with a valid `v1` serialization array. Existing NIP-01 `id` calculation helpers and unsigned-event pipelines therefore work without modification.

### Witness encoding

Verifiers dispatch event verification by `sig` length: `len(sig) == 128` selects `v0` BIP-340 verification, whereas `len(sig) > 128` selects `v1` witness verification.

For `v1` events, verifiers MUST reject `sig` values that:

- contain padding (`=`), whitespace, or characters outside the RFC 4648 Section 5 `base64url` alphabet;
- carry non-zero unused trailing bits in the final character; or
- do not match the decoded byte length rules defined for `type_byte` (`7,221` bytes for `0x01`, `7,317` bytes for `0x02`, or suite-defined framing for future variable-length suites).

Because `7,221` and `7,317` are both exact multiples of 3, `0x01` and `0x02` witnesses occupy `9,628` and `9,756` `base64url` characters with no unused trailing bits. Future variable-length `type_byte` specifications MUST still enforce zeroed trailing bits in decoders.

## Signing and verification

### Key generation and signing

1. Select `nonce` in `0x00..0xff` (RECOMMENDED: smallest qualifying byte) such that `pubkey_bytes = SHA-256("nostr:pubkey:v1" || type_byte || nonce || raw_pk)` satisfies `is_off_secp256k1(pubkey_bytes) == true`, and encode `pubkey` as 64 lowercase hex characters.
2. Serialize `[0, pubkey, created_at, kind, tags, content]` per NIP-01 and compute `id_bytes = SHA-256(serialized_utf8)`. Encode `id` as 64 lowercase hex characters.
3. Compute `raw_sig`:
   - For `0x01`: `ML-DSA-87.Sign(sk_mldsa87, M=id_bytes, ctx="nostr:event:v1:ml-dsa-87")`.
   - For `0x02`: `BIP340.Sign(sk_secp256k1, SHA-256("nostr:event:v1:hybrid-ecc" || id_bytes)) || ML-DSA-87.Sign(sk_mldsa87, M=id_bytes, ctx="nostr:event:v1:hybrid-pq")`.
4. Set `sig = base64url(type_byte || nonce || raw_pk || raw_sig)`.

### Verification (`len(event.sig) > 128`)

1. Parse `event.pubkey` as 32 bytes (`64` lowercase hex characters).
2. Validate and decode `event.sig` as canonical unpadded `base64url`. Extract `type_byte = witness[0]` and `nonce = witness[1]`, verify that `type_byte` is supported and `len(witness)` matches the suite (`7,221` bytes for `0x01`, `7,317` bytes for `0x02`), and split `witness[2..]` into `raw_pk` and `raw_sig`.
3. Verify that `SHA-256("nostr:pubkey:v1" || type_byte || nonce || raw_pk) == pubkey_bytes`.
4. Verify that `is_off_secp256k1(pubkey_bytes) == true`.
5. Verify that `event.id` is 64 lowercase hex characters, recompute `id_bytes = SHA-256(UTF-8(json([0, pubkey, created_at, kind, tags, content])))`, and verify that `hex(id_bytes) == event.id`.
6. Verify `raw_sig` against `raw_pk` and `id_bytes`:
   - For `0x01`: `ML-DSA-87.Verify(pk_mldsa87, M=id_bytes, sig_mldsa87, ctx="nostr:event:v1:ml-dsa-87")`.
   - For `0x02`: BOTH `BIP340.Verify(pk_secp256k1, SHA-256("nostr:event:v1:hybrid-ecc" || id_bytes), sig_secp256k1)` AND `ML-DSA-87.Verify(pk_mldsa87, M=id_bytes, sig_mldsa87, ctx="nostr:event:v1:hybrid-pq")`.

Verifiers SHOULD execute steps 1–5 before step 6, and relays SHOULD check duplicate `event.id` entries and replaceable-event timestamp ordering before step 6 so duplicate or superseded gossip deliveries do not trigger signature verification. Ordering step 3 (`SHA-256`) ahead of step 4 (`is_off_secp256k1`) rejects mismatched witnesses before running field exponentiation, and relays MAY cache `is_off_secp256k1` results for previously verified `pubkey_bytes`. When a relay declines a future optional `type_byte` not listed in its `v1_pubkey_types`, it SHOULD return an `"unsupported: ..."` NIP-01 `OK` message rather than `"invalid: ..."`.

## Protocol interoperability and relay behavior

### Filters, tags, and storage indexes

Because `v1` pubkeys retain NIP-01's 32-byte (64 lowercase hex) representation, `authors`, `#p`, and `#a` filters, `p` and `a` tags, and 32-byte binary database schemas operate identically across `v0` and `v1`. Regular, replaceable (`0`, `3`, `10000–19999`), ephemeral (`20000–29999`), addressable (`30000–39999`), and deletion (`5`) semantics are unchanged: because `v0` keys are strictly on-curve and `v1` keys are strictly off-curve, a shared 32-byte `(pubkey, kind)` or `(pubkey, kind, d)` index cannot suffer cross-version overwrites.

### NIP-19, NIP-05, and legacy relays

Off-curve 32-byte `v1` pubkeys encode directly into standard NIP-19 `npub1`, `nprofile1`, and `naddr1` strings as well as NIP-05 `nostr.json` mappings, allowing legacy `v0` clients to follow, mention, and index `v1` accounts. Clients supporting this NIP MAY test `is_off_secp256k1(pubkey_bytes)` when decoding an `npub1` to indicate post-quantum status and disable legacy `secp256k1` ECDH messaging options; legacy clients attempting NIP-04 or NIP-44 ECDH against an off-curve `npub1` fail closed during `lift_x`. Relays that do not implement this NIP reject `v1` events while continuing to accept `v0` events that tag `v1` pubkeys. Relays MUST NOT strip or downgrade `v1` signatures.

### NIP-42, NIP-98, and NIP-11 advertisement

Clients MAY sign NIP-42 (`kind:22242`) and NIP-98 (`kind:27235`) authentication events as `v1` events when communicating with endpoints that support this NIP. HTTP services accepting `v1` NIP-98 events SHOULD configure reverse proxies to accept `Authorization` headers of at least 16 KB, as outer Base64 encoding expands a \~10 KB `v1` event to roughly 13–15 KB (exceeding common 8 KB proxy defaults).

Until this draft receives an upstream integer NIP number, relays MUST NOT advertise it in NIP-11 `supported_nips`; relays implementing this specification advertise `"nip-pq"` in NIP-11 `supported_extensions` and SHOULD advertise supported `v1` suite IDs and a `max_message_length` of at least `16384` bytes (`65536` bytes or higher RECOMMENDED) in their NIP-11 document:

```json
{
  "supported_nips": [1, 11],
  "supported_extensions": ["nip-pq"],
  "limitation": {
    "max_message_length": 65536
  },
  "v1_pubkey_types": [1, 2]
}
```

Relays advertising `"nip-pq"` MUST support types `1` (`0x01`) and `2` (`0x02`); future NIPs defining additional `type_byte` suites MAY advertise them in `v1_pubkey_types`.

## Security considerations and limitations

### Suite selection and post-quantum longevity

Suite `0x02` (`secp256k1+ml-dsa-87`) is RECOMMENDED as the default for new identities. It remains unforgeable as long as either `secp256k1` or `ML-DSA-87` holds, adding 96 raw bytes (128 `base64url` characters) over `0x01`. Because `pubkey` commits jointly to both public keys and verification requires both signatures, a `0x02` identity remains secure even after a quantum computer breaks `secp256k1`; users on `0x02` do not need a second migration to `0x01`.

Suite `0x01` (`ml-dsa-87`) is intended for environments that avoid elliptic-curve signing dependencies or rely on hardware modules, such as Apple Secure Enclave, that expose `ML-DSA-87` natively without `secp256k1` (checking `is_off_secp256k1` requires only modular arithmetic modulo $p$, not elliptic-curve group operations). Two limitations apply to `0x01`. First, non-exportable hardware enclave keys cannot be backed up to a mnemonic seed, so device failure permanently strands a standalone `0x01` identity unless paired with a future delegated-key or multi-branch recovery scheme. Second, while `ML-DSA-87` targets NIST Category 5 lattice security, end-to-end collision resistance for event `id` digests and off-curve `pubkey` commitments remains bounded by `SHA-256` at roughly 128 bits and 127.5 bits of classical security, respectively.

### Key derivation independence

When deriving keys from a BIP-39 mnemonic (NIP-06) or master seed, post-quantum secret keys MUST NOT be derived from a classical `secp256k1` private key (`nsec`); classical and post-quantum keys MUST be derived via distinct domain-separated KDF paths from a master seed of at least 256 bits. Similarly, when generating a `0x02` hybrid keypair directly from random entropy without a mnemonic, `sk_secp256k1` and the 32-byte FIPS 204 key-generation seed $\xi$ (`ML-DSA.KeyGen_internal`) MUST be drawn from independent randomness or distinct KDF labels and MUST NOT share the same 32-byte buffer. Reusing the same 32-byte value across both algorithms would allow an adversary who recovers `sk_secp256k1` via a quantum computer to reconstruct the `ML-DSA-87` private key as well.

### Resource usage and witness storage

A `v1` witness adds roughly 9.6–9.8 KB of `base64url` data to each event. Relays SHOULD enforce `max_message_length` prior to JSON parsing and offload cryptographic verification from network I/O threads. For `0x02` events, verifiers MAY check the faster BIP-340 signature first and fail fast on mismatch. Because `type_byte || nonce || raw_pk` resides inside `sig` (outside `id`) and is uniquely bound to `pubkey`, relays MAY normalize `(pubkey_bytes -> type_byte || nonce || raw_pk)` once per author in local storage and store only `raw_sig` per event, reducing witness disk usage by \~2.6 KB (36%) per event while reconstructing `sig` verbatim when serving `REQ` responses.

### Scope boundaries and future extensions

Linking an existing on-curve `v0` `npub` to an off-curve `v1` `pubkey` requires a separate migration specification; because Nostr `created_at` timestamps are self-asserted, any `v0`-signed migration link will require pre-quantum time anchoring (such as NIP-03 OpenTimestamps proofs or first-seen pinning prior to a deprecation cutoff) to resist backdated forgery after `secp256k1` is broken. Payload confidentiality likewise requires a separate specification: `v1` `pubkey` commitments authenticate signatures only, so post-quantum equivalents to NIP-04, NIP-44, and NIP-17 must publish dedicated KEM prekeys or MLS key packages signed by the `v1` identity. Finally, future NIPs MAY allocate new `type_byte` values—for example, hash-only FIPS 205 `SLH-DSA` suites, threshold multisig, or P2MR-style Merkle commitments pairing a fast `ML-DSA-87` everyday branch with a cold `SLH-DSA` recovery branch—without modifying NIP-01's 32-byte `pubkey` format or `[0, ...]` event ID serialization.

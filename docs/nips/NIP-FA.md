NIP-FA
======

Federated Identity Adapter
--------------------------

`draft` `optional`

**Depends on**: NIP-FI (Federated Identity), NIP-98 (HTTP Auth), NIP-42 (Authentication of Clients to Relays). [Bound sessions](#bound-sessions) also use [RFC 9449](https://www.rfc-editor.org/rfc/rfc9449) (DPoP).

## Abstract

This NIP defines a provider-neutral HTTP contract between a Nostr client and an enterprise identity adapter. The adapter authenticates a user through a browser login, holds an adapter session for that user, and issues short-lived [NIP-FI](NIP-FI.md) assertions that bind the user to a Nostr key the client proves it controls with [NIP-98](https://github.com/nostr-protocol/nips/blob/master/98.md).

It also defines how a client obtains and uses an owner-authorized grant for an agent key, and an optional profile that binds the adapter session to a key the client holds.

The adapter MAY use an OIDC or SAML provider, LDAP, or any other upstream identity system behind this boundary. Clients do not implement or depend on that upstream protocol. Discovery of which relays require enterprise identity, and of which adapter serves them, is outside this NIP.

## Terminology

The key words "MUST", "MUST NOT", "REQUIRED", "SHALL", "SHALL NOT", "SHOULD", "SHOULD NOT", "RECOMMENDED", "NOT RECOMMENDED", "MAY", and "OPTIONAL" in this document are to be interpreted as described in BCP 14 [RFC 2119](https://www.rfc-editor.org/rfc/rfc2119) [RFC 8174](https://www.rfc-editor.org/rfc/rfc8174) when, and only when, they appear in all capitals, as shown here.

- **adapter**: The HTTP service implementing this NIP. `{adapter_base}` is its base URL. The adapter is a NIP-FI assertion issuer, or fronts one: the assertions it returns are verified by relays exactly as NIP-FI assertions from that issuer.
- **adapter session**: The opaque `session_token` the adapter issues after browser login, and the fixed lifetime it describes.
- **bound session**: An adapter session that the adapter accepts only together with a DPoP proof from the key it was bound to at login. See [Bound sessions](#bound-sessions).
- **agent grant**: The opaque credential an adapter issues for one agent key under an owner authorization.
- **handoff secret**: A high-entropy random value the client generates per login and reveals only during code exchange.

## Browser login

The client MUST generate a high-entropy handoff secret and a `state`, prepare to receive its [callback](#callbacks), and open:

```text
GET {adapter_base}/v1/login/start?return_to={callback_url}&handoff_challenge={base64url(sha256(handoff_secret))}&handoff_challenge_method=S256&state={state}
```

`state` is an unpadded base64url string of 22 to 128 characters that decodes to at least 16 random bytes, new for every login. A client with a loopback callback MAY omit it if the path of its `return_to` carries an unguessable value, new for every login, such as a random UUID. It SHOULD do so unless it knows that the adapter returns `state`.

The adapter authenticates the user however the operator chooses, binds the completed browser login to `handoff_challenge`, and redirects to the exact `return_to`. Success redirects to:

```text
{callback_url}?code={single_use_code}&iss={adapter_base}&state={state}
```

Failures MAY redirect to the same callback with `error`, `iss`, `state`, and optional `error_description` query parameters.

On every redirect to the callback, success or failure:

- The adapter MUST add `iss`, its own `{adapter_base}`, which tells the client which adapter answered ([RFC 9207](https://www.rfc-editor.org/rfc/rfc9207)). Operators and clients MUST configure `{adapter_base}` with the `https` scheme, a lowercase host, no default port, and no trailing slash, query, or fragment, so that both hold the same string. It can differ from the `iss` claim of the NIP-FI assertions the adapter returns.
- The adapter MUST return the client's `state` unchanged, and MUST leave `state` out if the client sent none.
- The adapter MUST form-encode every value it adds, so that a value such as `state` cannot add or hide another parameter.

The code alone is not a credential. The adapter MUST accept it only when the exchange presents the matching handoff secret, MUST accept each code at most once, and SHOULD expire unexchanged codes within minutes. Adapters MUST reject any `handoff_challenge_method` other than `S256`.

Browser navigation MAY follow the adapter's identity-provider redirects. The non-browser adapter calls below MUST NOT depend on redirect handling.

### Callbacks

The client's `callback_url` MUST take one of these forms, and MUST NOT contain user information, a query, or a fragment:

| Form | Example | Rule |
|---|---|---|
| Loopback ([RFC 8252 §7.3](https://www.rfc-editor.org/rfc/rfc8252#section-7.3)) | `http://127.0.0.1:49152/callback` | The `http` scheme with a loopback IP literal host (`127.0.0.1` or `[::1]`) |
| Claimed `https` URL ([RFC 8252 §7.2](https://www.rfc-editor.org/rfc/rfc8252#section-7.2)) | `https://app.example.com/auth/callback` | A URL on a domain the app's publisher controls, which the operating system opens in that app |
| Private-use scheme ([RFC 8252 §7.1](https://www.rfc-editor.org/rfc/rfc8252#section-7.1)) | `com.example.app:/auth/callback` | A scheme that is a domain name the app's publisher controls, in reverse order |

Adapters SHOULD accept loopback callbacks on any port, as recommended by [RFC 8252 §7.3](https://www.rfc-editor.org/rfc/rfc8252#section-7.3), and with any path. They MUST reject any `http` callback whose host is not exactly `127.0.0.1` or `[::1]`, including `localhost` and other `127.0.0.0/8` addresses.

The other two forms are app callbacks. Adapters MUST reject every `return_to` that is neither a loopback callback nor an app callback their operator configured. They MUST compare app callbacks as whole strings, exactly ([RFC 9700 §2.1](https://www.rfc-editor.org/rfc/rfc9700#section-2.1)), and MUST NOT accept a pattern, a prefix, or every URL of a scheme or host. Publishers SHOULD document the exact app callbacks of each app, so that operators can configure them.

Adapters MUST NOT redirect to a callback they reject, not even with an `error`.

Clients SHOULD use a claimed `https` URL rather than a private-use scheme where the platform allows it, because the operating system then guarantees which app receives the callback. Any app can register a private-use scheme, start its own login with its own handoff secret, and receive the code. Before redirecting a code to a private-use scheme, the adapter SHOULD therefore have the user act in the browser during that login, by signing in or by confirming the account, and SHOULD NOT complete the login silently ([RFC 8252 §8.6](https://www.rfc-editor.org/rfc/rfc8252#section-8.6)). It MAY do the same for loopback callbacks, which any program on the device can use.

### Checking the callback

Before it acts on `code` or `error`, the client MUST check that:

1. **The callback belongs to this login.** It carries exactly one `state`, equal to the one the client sent. If the client put the value in the path instead, the path matches. The client MUST NOT act on any other callback, and SHOULD keep waiting for the right one, so that a forged callback cannot cancel the login.
2. **The adapter is the one the login started with.** The callback carries exactly one `iss`, and its decoded value equals the `{adapter_base}` the client opened, compared as strings. If not, the client MUST end the login and MUST NOT exchange the code.

A client that can only interact with one adapter MAY skip the second check ([RFC 9700 §4.4.2](https://www.rfc-editor.org/rfc/rfc9700#section-4.4.2)). Every other client MUST treat a missing `iss` as a failed check, unless its publisher configured the adapter the login started with and knows that this adapter does not send `iss` yet.

## Code exchange

The client MUST exchange the browser code with an HTTP client that does not follow redirects, and MUST treat any 3xx response as a failed exchange, so that `{code, handoff_secret}` is never replayed to a redirect target.

```http
POST /v1/login/exchange
Content-Type: application/json

{
  "code": "single-use-code-from-callback",
  "handoff_secret": "base64url-random-secret"
}
```

Success response:

```json
{
  "session_token": "opaque-adapter-session-token",
  "expires_at": "2026-09-23T21:00:00Z",
  "email": "employee@example.com",
  "profile_projection": {
    "username": "employee",
    "display_name": "Employee Name"
  }
}
```

`expires_at` is an [RFC 3339](https://www.rfc-editor.org/rfc/rfc3339) timestamp. `email` and `profile_projection` are OPTIONAL. See [Privacy](#privacy) for when a client may publish `profile_projection`.

The exchange `expires_at` and a later session-check `expires_at` MUST describe the same fixed adapter session. After code exchange, the client MUST call `/v1/session` before committing the login. Clients MUST compare the two values as instants, not as strings, and MUST reject the login when they differ, so a code exchange cannot commit a different session than the one verified by `/v1/session`.

## Session check

The client checks or reuses an adapter session with an HTTP client that does not follow redirects, and MUST treat any 3xx response as a failed session check, so that Bearer session credentials are never replayed to a redirect target.

```http
GET /v1/session
Authorization: Bearer {session_token}
```

The success response uses the same shape as the exchange response, except `session_token` is omitted:

```json
{
  "expires_at": "2026-09-23T21:00:00Z",
  "email": "employee@example.com",
  "profile_projection": null
}
```

The adapter MUST return 401 `session_required` or `session_expired`, with the same body shape and meaning as in [Denials](#denials), when the token is missing, invalid, or expired. The client MUST discard the adapter session, and only the adapter session, on those responses. Clients MUST handle 429, 5xx, and network failures as in [Denials](#denials): keep the session and retry with bounded backoff. Any other non-success response is a failed check that does not discard the session.

## Relay assertion

Before connecting to a NIP-FI-protected relay, the client asks the adapter for a short-lived NIP-FI assertion naming the Nostr key it will connect with. The request carries two credentials: the adapter session, which proves who the user is, and a NIP-98 proof, which proves the client controls the key.

```http
POST /v1/identity/assertions
Authorization: Bearer {session_token}
Nostr-Authorization: Nostr {base64-NIP-98-event}
Content-Type: application/json

{
  "relay_url": "wss://community.example.com",
  "nostr_pubkey": "<64-char lowercase hex public key>"
}
```

- `relay_url` selects an adapter-configured relay; the adapter MUST NOT fetch it. An adapter MAY obtain its exact relay list from a configured, authenticated source; it MUST still compare `relay_url` exactly. Clients MUST send it in the canonical form `wss://host[:port]`, with the scheme in lowercase, a DNS host as its lowercase ASCII (A-label) form with no trailing dot, an IPv4 host in dotted-decimal form, an IPv6 host in brackets in its [RFC 5952](https://www.rfc-editor.org/rfc/rfc5952) text form (for example `wss://[2001:db8::1]:8443`), the default port omitted, and no trailing slash, path, query, or fragment. Relay authorities on port 80 are not supported: clients MUST NOT send, and adapters MUST NOT configure, a `relay_url` with port 80. Adapters MUST configure relays in this canonical form and MUST compare `relay_url` against it exactly. An unknown relay MUST be rejected with 403 `authorization_denied`.
- `nostr_pubkey` is the lowercase hex key the client will authenticate to the relay with. The NIP-98 event MUST be signed by this key, use kind `27235`, carry exactly one `u` tag equal to the absolute URL of this endpoint, exactly one `method` tag of `POST`, and exactly one `payload` tag equal to the lowercase hex SHA-256 of the exact request body bytes. Its `created_at` MUST be no more than 120 seconds old and MUST NOT be more than 120 seconds in the future.
- The client SHOULD add a `nonce` tag with a random value of at least 128 bits, and MUST then sign a fresh proof, with a new nonce, for every attempt, including retries. A proof that carries a `nonce` tag is single-use: the adapter MUST reject a proof whose event `id` it has already accepted on this route with 403 `invalid_proof`. The adapter MUST remember accepted event ids for longer than a proof's `created_at` stays acceptable. If it cannot check this, for example because its replay store is unavailable, it MUST NOT issue and MUST answer 503 `issuance_unavailable`. A proof without a `nonce` tag is not required to be single-use, so clients that resend the same proof on retry keep working. On a [bound session](#bound-sessions), every proof is single-use, with or without a `nonce` tag.
- The request body is limited to 4096 bytes and MUST NOT be content-encoded. A content-encoded body, such as a gzipped body, MUST be rejected with 400 `invalid_request`. Unknown fields MUST be rejected with 400 `invalid_request`.
- Credential handling is covered in [Security Considerations](#security-considerations).

Success response (`200`, `Cache-Control: no-store`):

```json
{
  "assertion": "<compact-JWS-assertion>",
  "nostr_pubkey": "<64-char lowercase hex public key>",
  "expires_at": 1790000300
}
```

`expires_at` is the assertion `exp` as Unix seconds. The assertion lifetime, `exp - iat`, is the adapter operator's policy. Adapters MUST NOT set `exp` later than the adapter session's expiry, and MUST keep the lifetime within the `maximum_assertion_age` the relay is configured to accept for the adapter's issuer; the relay rejects an assertion that exceeds it. Clients MUST NOT refuse an assertion solely because of its lifetime. The lifetime bounds how long a revoked key can keep reconnecting after a relay restart, because a relay MAY forget active [NIP-FI](NIP-FI.md) deny entries on restart; operators SHOULD choose it with that exposure in mind.

Adapters MUST issue dedicated [NIP-FI](NIP-FI.md) assertions whose protected `typ` is exactly `nip-fi+jwt` and that carry the NIP-FI required claims; as NIP-FI requires, `sub` is never an email address. The assertion's `aud` MUST be `https://` followed by the authority of the canonical `relay_url`, unchanged: `wss://community.example.com` maps to `https://community.example.com`, `wss://c.example.com:8443` to `https://c.example.com:8443`, and `wss://[2001:db8::1]:8443` to `https://[2001:db8::1]:8443`. This is the canonical host URI of the community the relay resolves from the connection's `Host`. The assertion's `nostr_pubkey` MUST be the key that signs the NIP-42 relay login; the relay rejects any other key. Clients MUST reject a response whose `nostr_pubkey` differs from the key sent in the request.

An adapter MUST NOT issue an assertion for an agent key through a user's own authentication. It MUST issue agent-key assertions only under an owner-authorized grant: a durable record, created through the owner's own authentication, that binds the agent key to the owner. A grant MAY be held by the agent as a credential or kept by the adapter for agents it operates. The adapter MUST issue only while the owner authorization recorded in the grant remains valid. Revoking the owner MUST invalidate every grant the owner authorized before the revocation, and a later authentication by the owner MUST NOT revalidate them. To revoke live sessions and pending deferred actions (such as [NIP-SL](NIP-SL.md) scheduled sends) of both the owner and their agents, the adapter sends a [NIP-FI](NIP-FI.md#deferred-actions) disconnect command for the owner's key (`nostr_owner_pubkey`). Agent-key assertions follow NIP-FI "Agent keys". [Agent keys](#agent-keys) defines the grant routes.

A client that rejects a `200` response, including one it cannot parse, MUST treat it as a refusal: keep the session, show it as refused, and not retry automatically.

### Denials

Denials return a JSON body `{"error": "<code>"}` with `Cache-Control: no-store`. Clients MUST take the client action listed for each code:

| Status | `error` | Meaning | Client action |
|---|---|---|---|
| 400 | `invalid_request` | Malformed body, unknown fields, a missing or repeated `Nostr-Authorization` header, a repeated `Authorization` header, or any session credential other than exactly one `Authorization: Bearer` header. A [bound session](#bound-sessions) uses the credentials and denials defined there | Keep the session, show the error, do not retry automatically |
| 401 | `session_required` | No adapter session was presented, or the presented one is not usable | Clear the adapter session and return to browser login |
| 401 | `session_expired` | The adapter session ended | Clear the adapter session and return to browser login |
| 401 | `fresh_authentication_required` | The action needs a more recent identity-provider sign-in, for example a first binding of a Nostr key | Keep the current session, ask the user to complete a fresh browser login, then retry the action with the new session and fresh proofs |
| 403 | `authorization_denied` | The user or relay is not authorized for assertions | Keep the session, disconnect from that relay, show access denied, do not retry automatically; a manual retry or app restart asks again |
| 403 | `invalid_proof` | The NIP-98 proof failed verification, or a single-use proof was already accepted | Keep the session, show the error, do not retry automatically |
| 403 | `binding_mismatch` | The adapter has bound this user to a different Nostr key | Keep the session, show the error, do not retry automatically |
| 413 | `request_too_large` | The body exceeds 4096 bytes | Keep the session, show the error, do not retry automatically |
| 429 | `rate_limited` | Too many requests | Keep the session, retry with bounded backoff |
| 503 | `issuance_unavailable` | The adapter could not issue an assertion | Keep the session, retry with bounded backoff |

Clients MUST keep the session and retry 429 and any 5xx status with bounded backoff, whatever the `error` code. Clients MUST treat any other status, or a 400/401/403/413 with a code this NIP does not define, as a refusal: keep the session, show it as refused, and not retry automatically.

A missing session MUST be reported as 401 `session_required`, never 400. Clients MUST handle network failures like 429 and 5xx: keep the session and retry with bounded backoff. Clients SHOULD honor `Retry-After` when present, and SHOULD show the failure to the user after a bounded number of attempts.

An adapter MAY return `session_required` for an invalid, expired, or revoked credential; adapters that distinguish ended sessions MAY return `session_expired`. Clients MUST handle both identically.

`fresh_authentication_required` applies to both Bearer and bound sessions. It does not mean the current session has ended. How recent a sign-in must be is adapter policy. Clients MUST preserve the current session until a replacement is obtained, and MUST NOT turn a refused or cancelled fresh login into an automatic login loop.

## Agent keys

An agent key acts for an owner key under an owner-authorized grant (see [Relay assertion](#relay-assertion)). This section defines the grant a client holds for an agent key it controls, the assertion request made with it, and the owner's revocation. An adapter that operates an agent itself MAY keep the grant internally and issue that agent's assertions without these routes.

The owner authorization is a [NIP-OA](NIP-OA.md) `auth` tag, sent as the compact JSON array of its four strings. The adapter MUST verify the tag as NIP-OA defines, with the agent key as `event.pubkey`, and MUST refuse a tag whose owner is not the owner key the adapter has bound to the authenticating user. Adapters MUST accept tags with empty conditions, and MUST refuse a tag carrying any condition clause they do not support.

### Agent grant

A client holding both the owner's adapter session and the agent key exchanges them for an agent grant, using the [RFC 8693](https://www.rfc-editor.org/rfc/rfc8693) token exchange. The client MUST send it with an HTTP client that does not follow redirects, and MUST treat any 3xx response as a failed exchange.

```http
POST /v1/nip-fi/agent-grant
Content-Type: application/x-www-form-urlencoded
Nostr-Authorization: Nostr {base64-NIP-98-event}

grant_type=urn%3Aietf%3Aparams%3Aoauth%3Agrant-type%3Atoken-exchange
&subject_token={session_token}
&subject_token_type=urn%3Anostr%3Aparams%3Aoauth%3Atoken-type%3Anip-fa-session
&requested_token_type=urn%3Anostr%3Aparams%3Aoauth%3Atoken-type%3Anip-fi-agent-grant
&agent_pubkey={64-char lowercase hex agent public key}
&owner_attestation={NIP-OA auth tag JSON}
```

- The body MUST contain exactly these six fields, each once. Unknown or repeated fields MUST be rejected with 400 `invalid_request`. `grant_type`, `subject_token_type`, and `requested_token_type` MUST have exactly the values shown.
- The session travels only as `subject_token`. The adapter MUST reject the request with 400 `invalid_request` when it also carries an `Authorization` header or a cookie.
- The NIP-98 event MUST be signed by `agent_pubkey` and follow the [Relay assertion](#relay-assertion) proof rules for this endpoint's URL and the exact form body bytes. A request without exactly one `Nostr-Authorization` header MUST be rejected with 400 `invalid_request`.
- Each proof is single-use on the agent grant and agent assertion routes: the adapter MUST reject a proof whose event `id` it has already accepted on that route, with 400 `invalid_request`, and clients MUST sign a fresh proof for every attempt, including retries.
- The body is limited to 8192 bytes and MUST NOT be content-encoded.

Success response (`200`, `Cache-Control: no-store`), in the [RFC 8693 §2.2.1](https://www.rfc-editor.org/rfc/rfc8693#section-2.2.1) shape:

```json
{
  "access_token": "opaque-agent-grant",
  "issued_token_type": "urn:nostr:params:oauth:token-type:nip-fi-agent-grant",
  "token_type": "N_A",
  "expires_in": 691200,
  "nostr_owner_pubkey": "<64-char lowercase hex owner public key>",
  "nip_fi_issuer": "https://issuer.example.com"
}
```

The grant's lifetime, and whether use extends it, is adapter policy; `expires_in` describes it when issued. Clients MUST reject a response whose `issued_token_type` or `token_type` differs from the values shown, whose `nostr_owner_pubkey` differs from the owner in the tag sent, or whose `access_token` or `nip_fi_issuer` is empty.

An agent key belongs to one owner for good. A successful enrollment, by this exchange or any other enrollment method an adapter offers, replaces every earlier grant for that agent key. The adapter MUST refuse with 400 `invalid_grant` an enrollment of an agent key it has bound to a different owner, or of an agent key that has been revoked. An expired grant does not end the enrollment: the owner MAY enroll the same agent key again under a valid owner authorization.

Exchange denials use the body shape of [Denials](#denials):

| Status | `error` | Meaning | Client action |
|---|---|---|---|
| 400 | `invalid_request` | Malformed form, a header rule above was broken, the NIP-98 proof failed verification, or the `subject_token` is invalid or unacceptable, including a session whose owner may not enroll agents, as [RFC 8693 §2.2.2](https://www.rfc-editor.org/rfc/rfc8693#section-2.2.2) requires. A [bound subject token](#using-a-bound-session) has additional proof denials | Show the error, do not retry automatically |
| 400 | `invalid_grant` | The owner authorization is invalid, the agent key cannot be enrolled, or a bound `subject_token` was sent without its DPoP proof | Show the refusal, do not retry automatically |
| 403 | `agent_unsupported` | The adapter does not issue agent grants | Show the refusal, do not retry automatically |
| 413 | `request_too_large` | The body exceeds 8192 bytes | Show the error, do not retry automatically |
| 429 | `rate_limited` | Too many requests or agents | Retry with bounded backoff |
| 503 | `issuance_unavailable` | The adapter could not issue a grant | Retry with bounded backoff |

### Agent assertion

The client requests an agent-key assertion with the grant in place of the adapter session:

```http
POST /v1/nip-fi/agent-assertion
Authorization: Bearer {agent_grant}
Nostr-Authorization: Nostr {base64-NIP-98-event}
Content-Type: application/json

{
  "relay_url": "wss://community.example.com",
  "nostr_pubkey": "<64-char lowercase hex agent public key>"
}
```

The body, the NIP-98 proof (signed by the agent key, for this endpoint's URL), the success response, and the client's response checks are those of [Relay assertion](#relay-assertion), except that the assertion's protected `typ` is exactly `nip-fi-agent+jwt` and it carries `nostr_owner_pubkey` as [NIP-FI](NIP-FI.md) "Agent keys" requires, and that its `exp` is not capped by any adapter session's expiry: the adapter MUST issue only while the grant and the owner authorization recorded in it are valid, and the assertion lifetime limits otherwise apply unchanged. Clients MUST reject an assertion whose `nostr_owner_pubkey` differs from the grant's, or whose `iss` differs from the grant response's `nip_fi_issuer`. The adapter MUST NOT accept an adapter session on this route, and MUST reject with 400 `invalid_request` a `nostr_pubkey` other than the grant's agent key.

Denials follow [Denials](#denials), with the grant in place of the session:

| Status | `error` | Meaning | Client action |
|---|---|---|---|
| 401 | `invalid_grant` | No grant was presented, or the grant is unknown, expired, or revoked, or its owner authorization has ended | Discard the grant; enroll again only through a new owner authorization |
| 403 | `authorization_denied` | The relay is not authorized for this agent's assertions | Keep the grant, disconnect from that relay, show access denied, do not retry automatically |
| 403 | `agent_unsupported` | The adapter does not issue agent assertions | Keep the grant, show the refusal, do not retry automatically |

The remaining codes and the rules for 429, 5xx, network failures, and undefined codes are as in [Denials](#denials), with "keep the session" read as "keep the grant".

### Agent revocation

The owner revokes one of their agents with their adapter session:

```http
POST /v1/nip-fi/agent-revoke
Authorization: Bearer {session_token}
Content-Type: application/x-www-form-urlencoded

agent_pubkey={64-char lowercase hex agent public key}
```

The body MUST contain exactly one field, `agent_pubkey`; any other form MUST be rejected with 400 `invalid_request`. The body is limited to 1024 bytes; a larger body MUST be rejected with 413 `request_too_large`.

Success response (`200`, `Cache-Control: no-store`): `{"revoked": true}`. Revocation is idempotent: revoking an agent the owner already revoked succeeds and changes nothing. The adapter MUST invalidate every grant for that agent key and stop issuing assertions for it, and MUST disconnect it with the [NIP-FI](NIP-FI.md) Admin disconnect API. Revocation MUST NOT affect the owner's own key or sessions. An agent key the session's owner never enrolled, including another owner's, MUST be answered as 404 `agent_not_found`, so revocation does not reveal other owners' agents. Session denials are as in [Session check](#session-check); a missing session is 401 `session_required`.

## Bound sessions

A bound session is OPTIONAL for both sides. It binds the adapter session to an asymmetric signing key that the client holds, as [RFC 9449](https://www.rfc-editor.org/rfc/rfc9449) (DPoP) describes. Without it, the holder of a leaked `session_token` can use it. With it, the holder also needs the key. The binding covers only client-to-adapter requests. The NIP-FI assertions that the adapter issues, and the relay's checks of them, do not change.

A client MUST NOT ask for a bound session unless it is configured to use one with this adapter. An adapter that does not offer bound sessions MUST refuse a login start that carries `dpop_jkt`. A client that asked for a bound session MUST NOT fall back to an unbound one.

### Signature algorithms

This NIP defines two proof profiles:

| JWS `alg` | Public `jwk` members | Maximum compact proof length | Use |
|---|---|---|---|
| `ML-DSA-87` | Exactly `kty` (`AKP`), `alg` (`ML-DSA-87`), and `pub`, as [RFC 9964](https://www.rfc-editor.org/rfc/rfc9964) defines. `pub` is the unpadded base64url encoding of the 2592-byte public key | 16384 ASCII characters | Preferred post-quantum profile |
| `ES256` | Exactly `kty` (`EC`), `crv` (`P-256`), `x`, and `y`. Each coordinate is an unpadded base64url encoding of 32 bytes | 8192 ASCII characters | Transitional compatibility profile |

Support for either profile is OPTIONAL. A client MUST select a profile permitted by its trusted configuration for this adapter. The adapter MUST independently allowlist the profiles it accepts; the proof's `alg` is not negotiation. A deployment that requires the post-quantum profile MUST reject `ES256`. If the selected profile or key is unavailable, the client MUST stop and report that condition; it MUST NOT retry with a weaker profile or a Bearer session.

New deployments SHOULD prefer `ML-DSA-87`. Before enabling a profile, operators MUST verify that the client, adapter, signing-key provider, and every HTTP intermediary support it and its size limit. The ML-DSA-87 proof embeds a 2592-byte public key and a 4627-byte signature; an 8192-byte header limit cannot carry it. A change of key or profile requires a fresh bound login. An existing session MUST NOT be rebound to a different key.

### Proofs

Each bound request carries exactly one `DPoP` header with a proof. A proof is a compact JWS:

- The protected header has exactly the members `typ`, `alg`, and `jwk`. `typ` is `dpop+jwt`; `alg`, the public `jwk`, and the compact proof length follow one of the configured [signature profiles](#signature-algorithms). Private key material MUST NOT appear in the proof. ML-DSA-87 signs the JWS signing input using the RFC 9964 algorithm with an empty context; a pre-hashed or composite signature is not this profile.
- The claims are exactly `jti`, `htm`, `htu`, `iat`, and, when the request carries a session token, `ath`.
  - `jti` is an unpadded base64url string of 22 to 128 characters that decodes to at least 16 random bytes.
  - `htm` is the request method.
  - `htu` is the absolute URL of the endpoint: `{adapter_base}` followed by the route path, with the `https` scheme, a lowercase host, no default port, and no query or fragment. Adapters MUST compare it exactly with the URL built from their own public base URL. Operators MUST configure `{adapter_base}` in this form.
  - `iat` is the signing time in Unix seconds. Adapters MUST reject a proof whose `iat` is more than 60 seconds old or more than 30 seconds in the future.
  - `ath` is the base64url SHA-256 of the session token, without padding. A proof without a token MUST NOT carry `ath`.
- The key thumbprint is the [RFC 7638](https://www.rfc-editor.org/rfc/rfc7638) SHA-256 thumbprint of the `jwk`, as base64url without padding. For `AKP`, the thumbprint includes `alg`, `kty`, and `pub` in that order, as [RFC 9964 §6](https://www.rfc-editor.org/rfc/rfc9964#section-6) defines. The resulting `dpop_jkt` remains 43 characters for either profile.

The adapter MUST check the signature, that the key thumbprint equals the session's bound thumbprint, and every rule above. Each proof is single-use: the adapter MUST reject a `jti` it has already accepted for that key, and MUST remember accepted `jti` values for longer than an `iat` stays acceptable. Clients MUST sign a new proof for every request, including retries.

### Bound login

The client generates or loads its key, and adds its thumbprint to the [browser login](#browser-login) URL:

```text
GET {adapter_base}/v1/login/start?return_to={callback_url}&handoff_challenge={challenge}&handoff_challenge_method=S256&state={state}&dpop_jkt={thumbprint}
```

`dpop_jkt` is valid only together with `handoff_challenge`. The adapter records it with the login. The [code exchange](#code-exchange) then adds a proof without `ath`, signed by that key:

```http
POST /v1/login/exchange
Content-Type: application/json
DPoP: {proof}
```

The body is unchanged. The adapter MUST redeem a code from a bound login only with a valid proof from the recorded key, and MUST NOT redeem a code from an unbound login as a bound session. The success response adds `"token_type": "DPoP"`. The client MUST reject a response to a bound exchange without that value. If the response is lost, the client starts a new login. It MUST NOT retry with a Bearer exchange.

Bound exchange denials use the body shape of [Denials](#denials):

| Status | `error` | Meaning | Client action |
|---|---|---|---|
| 400 | `invalid_dpop_proof` | The proof failed, or the adapter does not offer bound sessions | Show the error, do not retry automatically |
| 400 | `invalid_grant` | The code or handoff secret is invalid, expired, already used, or belongs to a different credential mode | Start a new login |
| 401 | `invalid_dpop_proof` | The exchange proof was already claimed | Show the error, do not retry automatically |
| 401 | `fresh_authentication_required` | The adapter requires a more recent identity-provider sign-in for a bound login | Start a new login |

Other statuses follow [Denials](#denials).

### Using a bound session

Wherever this NIP sends `Authorization: Bearer {session_token}`, a bound session sends instead:

```http
Authorization: DPoP {session_token}
DPoP: {proof with ath}
```

This applies to [Session check](#session-check), [Relay assertion](#relay-assertion), and [Agent revocation](#agent-revocation). In the [Agent grant](#agent-grant) exchange, the session still travels only as `subject_token`, and the request adds a `DPoP` proof whose `ath` covers `subject_token`. The agent's NIP-98 proof does not change.

The adapter MUST NOT accept a bound session token in any other form: not as `Authorization: Bearer`, not in a cookie, and not in an adapter-specific header. It MUST refuse a bound request that also carries a cookie. Clients MUST NOT send a bound token in any other form.

On a relay assertion with a bound session, the NIP-98 proof stays in `Nostr-Authorization` and is single-use, as [Relay assertion](#relay-assertion) states.

On Session check, Relay assertion, and Agent revocation, presenting a DPoP proof or `Authorization: DPoP` selects bound credential validation. These requests add the following denials to the route's table. A request with no session credentials still returns 401 `session_required`.

| Status | `error` | Meaning | Client action |
|---|---|---|---|
| 401 | `invalid_dpop_proof` | The `Authorization` or `DPoP` header is missing, repeated, or malformed, or the proof failed, was replayed, or is from another key | Keep the session, do not send it as Bearer, show the error, do not retry automatically |
| 503 | `dpop_unavailable` | The adapter cannot check proofs now | Keep the session, retry with bounded backoff and a new proof |

Agent grant has different credential placement: `Authorization` remains forbidden, and its presence is 400 `invalid_request`. A bound `subject_token` without a DPoP proof is 400 `invalid_grant`. When a DPoP proof is present, a repeated, malformed, replayed, wrong-key, or otherwise invalid proof is 401 `invalid_dpop_proof`; a proof-checking outage is 503 `dpop_unavailable`. Clients MUST keep the owner session, MUST NOT fall back to an unbound exchange, and MUST use a new proof on each permitted retry.

`session_required`, `session_expired`, and `fresh_authentication_required` keep their meanings from [Denials](#denials).

## NIP-FI assertion transport

The adapter session header above is only for client-to-adapter requests. It is not the relay's NIP-FI proof transport, and adapter sessions MUST use only `Authorization: Bearer`, or `Authorization: DPoP` with a `DPoP` proof for a [bound session](#bound-sessions), except in the [Agent grant](#agent-grant) exchange, where the session travels only as `subject_token`. The origin and redirect rules in [Security Considerations](#security-considerations) apply to it there too.

For HTTP routes protected by NIP-98, the relay proof uses the headers defined by [NIP-FI](NIP-FI.md):

```http
Authorization: Nostr <base64-NIP-98-event>
Nostr-Federated-Identity: Bearer <compact-JWS-assertion>
```

WebSocket connections send only `Nostr-Federated-Identity` on the upgrade request and then prove the key with NIP-42 AUTH. Blossom media routes carry a kind `24242` event in `Authorization`. See NIP-FI for both.

## Optional operator account deletion

For an approved account deletion, a relay operator can configure the adapter base URL
(`{adapter_base}`). Both routes accept authenticated POST requests from the authorized operator workload.
Adapters MUST restrict these routes to that workload and validate the target in
the configured identity domain. Clients and ordinary user sessions have no authority
to invoke them. The operator configures authenticated transport separately.

Both requests contain a `request_id` (the deletion UUID) and `pubkey` (the
human's lowercase hex public key). On success, return HTTP 200 and echo both
fields. The request ID correlates the operation with an approved deletion.
It does not by itself guarantee deduplication.

| Route | When called | Additional success fields |
| --- | --- | --- |
| `POST {adapter_base}/v1/identity/block-access` | Before local cleanup. Block new access and revoke existing sessions and agent authorizations for the target. | `identity_blocked: true`, `identity_revoked: true`, and an RFC 3339 `revoked_at` |
| `POST {adapter_base}/v1/identity/delete-account` | After local cleanup is verified. Remove the target's upstream login and adapter account. | `account_deleted: true` once both are gone |

Before returning a block receipt, the adapter MUST stop issuing NIP-FI assertions
for the user and for every agent grant the user authorized. It MUST disconnect
the user's key and each affected agent key using the
[NIP-FI issuer-to-relay Admin disconnect API](NIP-FI.md#admin-disconnect-api).

When a lookup succeeds and finds no adapter account for the key, either route MAY return HTTP 404 with exactly `{"error":"account_not_found","request_id":"…","pubkey":"…"}`. The ID and key MUST match the request. This response describes the adapter account only. Identity conflicts and dependency failures MUST return a different error.

A timeout, partial deletion, or response that fails to confirm the requested
operation requires inspection before another attempt. A deployment without
an identity provider can skip both operations and complete local cleanup.

## Security Considerations

- Clients MUST send `session_token` only to the adapter's origin (the scheme, host, and port of `{adapter_base}`), and MUST NOT send it to a relay or any other origin. A leaked session token lets its holder request assertions for a key they control until the adapter binds the user to a key.
- Clients MUST send agent grants only to the adapter's origin, under the same rule. Clients MUST NOT send a session token or agent grant through, or replay it to, a redirect target.
- Clients and adapters MUST NOT log credentials: the `Authorization`, `Nostr-Authorization`, and `DPoP` header values on every adapter request, including `/v1/session`; the `code` in the callback URL; the `code`, `handoff_secret`, and `session_token` values in the code exchange request and response; `subject_token`, `owner_attestation`, and `access_token` in the agent grant exchange.
- A claimed `https` callback opens as a web page when the app is not installed. Someone who gets a user to open a login they started holds that login's handoff secret, and could redeem a code that leaks from the page. The page MUST NOT log or keep the query. It SHOULD NOT load third-party resources, and SHOULD send `Referrer-Policy: no-referrer` ([RFC 9700 §4.2.4](https://www.rfc-editor.org/rfc/rfc9700#section-4.2.4)).
- The handoff secret does not stop a mix-up ([RFC 9700 §4.4](https://www.rfc-editor.org/rfc/rfc9700#section-4.4)). A hostile adapter can send the browser on to an honest adapter with the client's own `return_to`, `handoff_challenge`, and `state`. The honest adapter returns its code to the client, which would then hand the code and the handoff secret to the hostile adapter. The client's `iss` check stops this before the exchange. A [bound login](#bound-login) does not, because the hostile adapter can send a `dpop_jkt` of its own.

- A bound session resists a leaked session token, not a leaked key. A key stored in software can be copied by malware that runs as the user; a non-extractable hardware key resists that. This NIP does not define key attestation, so the adapter cannot tell the two apart.
- `ES256` is not post-quantum cryptography. Moving to a larger elliptic curve alone does not provide post-quantum security. The ML-DSA-87 profile upgrades the device proof only; it does not upgrade NIP-98, NIP-42, NIP-FI issuer signatures, TLS, or the upstream identity provider. Operators SHOULD inventory those dependencies and plan their migration separately. See the [NSA's December 2026 transition advisory](https://www.nsa.gov/Press-Room/Press-Releases-Statements/Press-Release-View/Article/4662430/nsa-advises-immediate-transition-to-post-quantum-cryptography-to-protect-nation/).
- The 30-second `iat` future limit for proofs is tighter than the 120-second NIP-98 window. A client whose clock runs ahead by more than that gets `invalid_dpop_proof` on every bound request.
- A block receipt confirms the adapter revoked access. Communities that admit users without federated identity can still accept the user’s or an agent’s key during cleanup or afterward.

## Privacy

NIP-FI's only public identity projection is the relay's verified profile, limited to fields the issuer marked publishable. Adapter responses are private login state by default. Clients MUST NOT publish `profile_projection` fields from an adapter response to a public Nostr profile unless the operator has explicitly opted into managed public profiles. This does not limit a client copying its own names from the relay's verified profile into its kind:0 on that relay, which NIP-FI allows: the copy reveals nothing that profile does not already publish there. Operators that want managed public profiles MUST make that an explicit policy choice and provide explicitly publishable `profile_projection` fields. Raw upstream claims, legal names, emails, issuer identifiers, subjects, and assertion contents MUST NOT be written to public Nostr events implicitly.

## Out of scope

- Discovery of which relays require enterprise identity and which adapter serves them.
- The upstream identity protocol between the adapter and its identity provider.

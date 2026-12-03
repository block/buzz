# Operator-Delivered Verified Profiles

`POST /operator/communities/verified-profile` publishes a member's verified
public name (the relay-signed kind-30382 used by
[profile search](profile-search.md)) from a current issuer-signed NIP-FI
assertion, without waiting for the member's device to reconnect. It never
writes kind-0, signs as the member, or changes access or membership.

## Request

Sign the request with the deployment operator's payload-bound NIP-98 against
`RELAY_OPERATOR_API_ORIGIN`. The operator allowlist and replay protection
apply. The body has exactly these fields; any other field is rejected:

```json
{
  "community_id": "<community UUID>",
  "expected_host": "workspace.example.org",
  "assertion": "<current human NIP-FI compact JWT>"
}
```

`expected_host` is the community's canonical host. It must match the host
stored for `community_id`, and the relay must serve it. The inbound Host of
the management request never selects a tenant.

## What the relay checks

- The relay has a stable key, and NIP-FI is enforced.
- The assertion passes the admission verifier for that community: trusted
  issuer, signature, audience, token class and validity window.
- The assertion is for a human with a public profile. Agent assertions carry
  no profile.
- The issuer has an enabled public-profile policy.
- Neither the shared deny map nor a community ban covers the key.
- The key is already a relay member, even on an open relay, since delivery
  proves no device possession. With `pubkey_allowlist_enabled` on, the key
  must also be on the pubkey allowlist.

The target key and names come only from the verified assertion.

## Responses

| Status | Body | Meaning |
|--------|------|---------|
| 200 | `{"status":"published","event":{...}}` | A new relay-signed kind-30382 was stored and broadcast. |
| 200 | `{"status":"not_written"}` | Nothing new was written: the assertion is unchanged, older than the current one, an equal-`iat` name change, or the key isn't eligible. This doesn't confirm the submitted name is current. |
| 400 | `invalid_request` | The body is malformed, has unknown fields, or `expected_host` isn't canonical. |
| 401 | | NIP-98 is missing, invalid, replayed, or doesn't bind the body. |
| 403 | `not_operator` | The signer isn't a deployment operator. |
| 403 | `community_not_served` | This relay doesn't serve the community's host. |
| 403 | `assertion_rejected` | The assertion failed verification or the deny map covers its key. |
| 403 | `public_profile_required` | The assertion carries no human public profile. |
| 403 | `issuer_publication_disabled` | The issuer has no enabled profile policy. |
| 404 | `community_not_found` | `community_id` doesn't exist or its host isn't `expected_host`. |
| 503 | `verified_profiles_disabled` | The relay has no stable key or doesn't enforce NIP-FI. |
| 503 | `authorization_unavailable` | Community resolution, the verifier, or the deny map is unavailable. Retry. |
| 503 | `publication_unavailable` | Storage failed. Retry. |

Within one issuer, assertions are ordered by `iat`. To change a name, deliver
a strictly newer assertion. Broadcast to live subscribers is best effort after
storage; clients that miss it read the stored event on their next fetch.
`buzz_verified_profile_total{outcome}` counts `published`, `broadcast_failed`,
`not_written` and `publication_failed`.

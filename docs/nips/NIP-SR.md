NIP-SR
======

Staff Role
----------

`draft` `optional` `relay`

**Depends on**: NIP-01, NIP-11, NIP-98

A deployment can have staff: operators and moderators who use its admin API,
which NIP-11 advertises as `admin_api`. This NIP lets a client learn whether
its own key is staff over the community connection it already has, so it can
show or hide staff screens without calling the admin host and reading a
refusal as the answer.

## Kind

| Kind | Name | Signer | Stored |
|------|------|--------|--------|
| `39012` | Staff role | relay | No; built for each query |

## Query

Send one filter to `POST /query`:

```json
[{"kinds": [39012], "#p": ["<your public key>"]}]
```

The request MUST carry a NIP-98 signature, even on a relay that accepts
unsigned reads. It SHOULD include the `payload` tag, because a relay that
enforces NIP-FI refuses `/query` without one.

`#p` MUST be the signer's own key. A relay MUST refuse another subject, a
second filter, or any other filter field with 400, so nobody can use this query
to find out who the staff are. The one optional field is `"limit": 1`.

The role belongs to the key that signs the request, so an agent learns its own
role, not its owner's.

## Response

An ordinary event array holding one event:

```json
[{
  "kind": 39012,
  "pubkey": "<relay public key>",
  "tags": [["d", "<your public key>"], ["p", "<your public key>"]],
  "content": "{\"role\":\"moderator\"}"
}]
```

| `role` | Meaning |
|--------|---------|
| `"operator"` | May moderate and manage staff |
| `"moderator"` | May moderate |
| `null` | Not staff |

The relay reads the same roster that its admin API checks. If it can't read
the roster, it MUST answer with an error, not with `null`.

An admin API can also run without key authentication, where whoever can reach
the admin host may read and nobody may act. No key has a role there, so the
content is `{"auth_mode":"disabled"}` and MUST NOT include `role`.

The array is empty when the relay has no admin API, or doesn't support this
NIP.

## Advertising support

A relay that supports this NIP lists `"nip-sr"` in its NIP-11
`supported_extensions`, whether or not it has an admin API. An empty array
from a relay that lists it means that the relay has no admin API. From a relay
that doesn't, it means only that the relay doesn't know this kind.

During a rolling deploy, an older node can still answer with an empty array
although a newer node listed `nip-sr`.

## Client behavior

- Verify the signature against the NIP-11 `self` key, and check that both tags
  name your key.
- Treat an empty array, or content with neither field, as "unknown", not as
  "not staff".
- `"auth_mode":"disabled"` doesn't say that you can reach the admin host. Every
  member gets this answer, so check with a read there before showing staff
  screens.
- Ignore content fields you don't know. Later versions may add some.
- Treat the role as a hint about what to show. It grants nothing: the admin
  API checks every request itself.
- Ask again when it matters, such as when the user opens settings. The event
  describes the roster at `created_at`, and the relay sends no update when a
  role changes.

The event is never stored or broadcast. Clients can't publish it, and a
WebSocket `REQ` for it returns nothing.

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

A relay with no admin API, or whose admin API doesn't check keys, has no staff.
It answers `null` to everyone.

If the admin API serves reads without checking keys, the content also holds
`"open_reads": true`:

```json
{"role": null, "open_reads": true}
```

Anyone who can reach the admin host may then read, and nobody may act. A relay
MUST leave the field out in every other case. Clients treat any value except
`true` as if it were missing.

An empty array means that the relay doesn't support this NIP.

## Advertising support

A relay that supports this NIP lists `"nip-sr"` in its NIP-11
`supported_extensions`, whether or not it has an admin API.

During a rolling deploy, an older node can still answer with an empty array
although a newer node listed `nip-sr`.

## Client behavior

- Verify the signature against the NIP-11 `self` key, and check that both tags
  name your key.
- Treat an empty array, an error, or content without a `role` as "unknown", not
  as "not staff".
- With `open_reads`, you can show staff screens read-only to anyone.
- Neither field says that you can reach the admin host, which may be on a
  private network. Check with a read there before showing staff screens.
- Ignore content fields you don't know. Later versions may add some.
- Treat the role as a hint about what to show. It grants nothing: the admin
  API checks every request itself.
- Ask again when it matters, such as when the user opens settings. The event
  describes the roster at `created_at`, and the relay sends no update when a
  role changes.

The event is never stored or broadcast. Clients can't publish it, and a
WebSocket `REQ` for it returns nothing.

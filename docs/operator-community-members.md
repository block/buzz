# Operator Community Membership

An identity server that syncs a community's roster from a directory group, for
example an Okta group pushed into Auth0 over SCIM, adds and removes members with
these routes. It never signs Nostr events: the relay applies each change with
the same code as a NIP-43 kind:9030 add or kind:9031 remove from the community
owner.

Both routes take NIP-98 requests for the URL under `RELAY_OPERATOR_API_ORIGIN`,
signed by a key in `RELAY_OPERATOR_PUBKEYS`, like the other
`/operator/communities` routes. Any other signer gets `403` with code
`not_operator`. A malformed body or query, a pubkey that is not 64 hex
characters, or an out-of-range `limit` gets `400` `invalid_request`. A community that is archived, deleting or deleted gets `404`
`community_not_found`, and a host this relay does not serve in single-community
mode gets `403` `community_not_served`.

## Add or remove a member

`POST /operator/communities/members`

```json
{ "community_id": "<uuid>", "pubkey": "<64-char hex>", "action": "add" }
```

`action` is `add` or `remove`. The response names the member and whether the
call changed the roster:

```json
{ "community_id": "<uuid>", "pubkey": "<lowercase hex>", "changed": true }
```

- **Add** makes the key a `member`, announces kind:8000, republishes the
  kind:13534 member list and joins the key to the community's default
  channels. Adding an existing member changes nothing, keeps its role, and
  resumes any unfinished default-channel joins. Admins and owners are managed
  in the app, not here.
- **Remove** deletes any member or admin, announces kind:8001, republishes the
  member list, and closes the key's live connections and those of the agents
  it owns, on every pod. Removing the owner is refused with `409` `is_owner`.
  Removing a key that is not a member changes nothing, but still closes its
  live connections and its agents'.
- `503` `revoke_incomplete` means the member row is gone but the relay could
  not look up the key's agents, so their connections may still be open. Retry
  the removal: it reports `changed: false` and repeats the revoke. The key's
  own connections are closed before this error is returned.
- `503` `unavailable` means the write failed and nothing changed. Retry it.

Agents hold membership through their owner, so they need no calls of their own.

## List members

`GET /operator/communities/members?community_id=<uuid>&after=<pubkey>&limit=<n>`

Returns one page of members ordered by pubkey:

```json
{
  "members": [{ "pubkey": "<lowercase hex>", "role": "member" }],
  "next_after": "<pubkey or null>"
}
```

`limit` defaults to 200 and must be 1 to 500. Pass `next_after` as `after` to
read the next page; `null` means this was the last one. Pages are keyed on the
pubkey, so they stay consistent while members join and leave. The query string
is part of the NIP-98 signed URL.

## Reconciling

Events from a directory can arrive late, out of order or not at all, so a
roster sync should also compare its group with the community on a timer: list
every page, add each group member that is missing, and remove each member the
group does not hold. Remove only after reading the whole group successfully, so
a failed or partial read never empties the community, and leave the `owner`
row alone.

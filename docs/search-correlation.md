# Optional search correlation in access logs

An operator may set `BUZZ_LOG_SEARCH_CORRELATION=true` to include bounded
client-supplied search identifiers in the existing access log. The setting is
**false by default**; invalid boolean configuration fails startup. It applies
fleet-wide to the configured relay process, not as a per-client consent control.
Ordinary log-level filters and access controls still apply.

Example text-search filter on WebSocket `REQ` or HTTP `POST /query`:

```json
{
  "kinds": [9],
  "search": "example words",
  "query_id": "11111111-2222-4333-8444-555555555555",
  "attempt": 2
}
```

The relay captures the extensions before `nostr::Filter` discards unknown keys;
they never participate in matching, authorization, quotas, subscription ownership
or cache keys. Clients that omit them are unchanged. Invalid metadata is ignored
without rejecting an otherwise valid read.

- `query_id`: optional, exactly 36 characters and parseable as a UUID; logged in
  canonical hyphenated form.
- `attempt`: optional with a valid query ID; an integer from 1 through 10,000.
  A present invalid attempt discards that filter's correlation tuple.
- Metadata is collected only for filters with a nonempty string `search`.
  Filter-only history reads and `COUNT`/artifact/sync routes do not opt in.
- At most the first ten filter positions contribute. Multi-filter requests keep
  their zero-based filter index, so IDs from different filters are not merged.

With the flag on, `req` and generic `/query` access lines may carry an additional
`search_queries` string containing JSON, for example:

```json
[{"filter":0,"query_id":"11111111-2222-4333-8444-555555555555","attempt":2}]
```

The field is absent with the flag off, with no valid metadata, or when the access
line is suppressed. WebSocket refusals before handler admission do not carry the
sidecar; an admitted handler's final access line can report a refusal, error or
aborted read. Metadata describes **what the client requested**, not proof that
search ran or completed. HTTP `/query` uses the same bounded projection after
its generic filters parse; strict specialized routes remain unchanged.

## Privacy and trust

Search text, filter values and arbitrary client strings are never newly logged.
The existing `search: true` summary remains. IDs are **untrusted correlation
metadata**, not an identity, authorization proof or guaranteed globally unique
join key; clients can spoof or reuse them. Correlate with the access line's
community, authenticated caller, request lifetime and outcome. Never turn query
IDs into metric labels/tags. Apply ordinary operator log access/retention policy.

This feature does not add raw search-query logging or storage. An identifier
alone cannot join to query text in logs that never retained it. Client telemetry
and server logs also require independent deployment/configuration and compatible
identifiers before any cross-system correlation exists. Any future raw-text
retention requires its own explicit policy and privacy review.

Rollback: unset the flag (or set false) and restart. There is no data/schema
migration, new endpoint, SDK/exporter, or change to query results. No deployment
is enabled by this source change.

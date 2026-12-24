# NIP-FI Community Issuer Bindings

A deployment that provisions communities under one host suffix, for example
`<name>.communities.buzz.xyz`, stores the NIP-FI issuers allowed to vouch for
each community in `community_nip_fi_issuers`. The relay writes these rows when
it creates a community; `buzz-admin nip-fi` backfills and edits them.

To make an existing community require federated sign-in, use the separate
[community policy management command](operator-nip-fi-upgrade.md).
An issuer binding alone does not change that community's required policy.
To admit listed Nostr keys without an external issuer, see the
[virtual issuer deployment guide](nip-fi-virtual-issuer-deployment.md).

A host may hold a binding only when it is exactly one DNS label under the
suffix, has no port, and is not *reserved*. A host is reserved when
`https://<host>` is a `command_audiences` entry of any issuer in
`BUZZ_NIP_FI_ISSUERS`, so a command audience can never become a community
assertion audience. The relay refuses to start while a reserved host holds a
binding, and the operator lookup route reports no issuers for a host that is not
bindable or for an issuer that is not configured.

A community with durable `requires_nip_fi=true` always retains its last issuer.
The internal `allow_last` exception for unbindable hosts cannot override this
policy. Bind a replacement first, or archive/delete the community for containment.
Bulk backfill skips required communities whose bindings are missing; its closing
report still counts them as unbound. Repair those bindings with an explicit bind.

## Configuration

`BUZZ_NIP_FI_PROVISION_BINDING` is read in every NIP-FI mode. Unset or empty
binds nothing.

```json
{
  "host_suffix": "communities.buzz.xyz",
  "authorized_issuers": ["https://app.builderlab.xyz/api/goose"]
}
```

- `host_suffix` is a lowercase domain name without a port or trailing dot.
- `authorized_issuers` is non-empty, and every entry must be an `issuer` in
  `BUZZ_NIP_FI_ISSUERS`. Each issuer is 1 to 2048 bytes.
- The suffix must not cover any `BUZZ_NIP_FI_COMMUNITIES` host, and every
  `canonical_uri` there must be readable. The relay and `buzz-admin` both
  refuse to start otherwise.

`buzz-admin` parses the same variables with the relay's parser. Run it with the
relay's environment: `BUZZ_NIP_FI_PROVISION_BINDING`, `BUZZ_NIP_FI_ISSUERS`,
`BUZZ_NIP_FI_COMMUNITIES`, and `DATABASE_URL`.

### Database community source

`BUZZ_NIP_FI_COMMUNITY_SOURCE=database` resolves communities from these
bindings instead of `BUZZ_NIP_FI_COMMUNITIES`. The relay refuses to start if
`BUZZ_NIP_FI_PROVISION_BINDING` is unset or `BUZZ_NIP_FI_COMMUNITIES` is set.
In `off` mode no snapshot is loaded.

| Variable | Default | Bound |
|----------|---------|-------|
| `BUZZ_NIP_FI_COMMUNITY_SOURCE` | `env` | `env` or `database` |
| `BUZZ_NIP_FI_SNAPSHOT_MAX_ROWS` | 1,000,000 | 1 to 10,000,000 community-issuer rows; a larger load fails |
| `BUZZ_NIP_FI_SNAPSHOT_REFRESH_TIMEOUT_MS` | 10,000 | under the 30s refresh interval |
| `BUZZ_NIP_FI_RESOLVER_NEGATIVE_CACHE_MAX` | 100,000 | 1 to 1,000,000 hosts |
| `BUZZ_NIP_FI_RESOLVER_MAX_INFLIGHT` | 8 | at least 1, clamped below the database pool size |

Each pod loads a snapshot before it binds any listener, and refreshes it
every 30s. A removed binding stops admitting new connections within 30s plus
the configured refresh timeout (40s by default) while refreshes succeed, and within two minutes of the last good load while they
fail. Open WebSocket sessions are not rechecked when a binding is removed;
they end at their own session deadline. Alert on
`time() - buzz_nip_fi_binding_snapshot_loaded_timestamp_seconds > 120` and on
`absent(buzz_nip_fi_binding_snapshot_loaded_timestamp_seconds)`.

## Initial policy on operator creation

A trusted NIP-98 operator may send `initial_requires_nip_fi: true` with
`create_only: true` to `POST /operator/communities`. The community, owner,
issuer bindings and required policy (generation 1) commit in one transaction.
Omitted, null or false creates an optional community at generation 0. A non-null
policy field without `create_only: true` returns 400
`initial_policy_requires_create_only`.

Required insertion needs an effective provision binding for the host; otherwise
400 `nip_fi_binding_required` leaves no row. Reserved hosts retain the existing
`reserved_host` refusal. The successful response includes the stored
`requires_nip_fi` and `status: "created"` for insertion or `"existed"` for a
same-owner replay. A replay changes neither policy nor bindings, including after
an operator disable or a change in issuer configuration. A different owner
retains the existing conflict. Legacy ensure and deployment bootstrap remain
optional and do not accept an explicit initial policy.

This policy is independent of `BUZZ_NIP_FI_CHANGES`. Mode `off` stores
it but bypasses enforcement. The production creation paths are operator
create-only, legacy operator ensure, and deployment bootstrap; only create-only
accepts this choice.

Upgrade the **whole serving relay fleet** before callers request true. Older
writers may ignore the unknown field and insert an optional row. Checking the
created response for stored true detects that incompatible writer, but cannot
undo its insertion; a later existing-row lookup remains read-only. Turn caller
targeting off before rolling back the relay. Turning it off affects future
insertions only; it does not clear existing policy.

## Commands

```sh
buzz-admin nip-fi backfill
buzz-admin nip-fi bind --host acme.communities.buzz.xyz --issuer https://issuer.example
buzz-admin nip-fi unbind --host acme.communities.buzz.xyz --issuer https://issuer.example
```

`backfill` binds the authorized issuers to every active, unbound, bindable
community, a page of 1000 hosts at a time. Archived communities are bound on
purpose, so unarchiving leaves a community that can log in. A community whose
deletion has started is skipped. It always prints its counts and exits 1 while
any bindable community remains unbound:

```json
{"rows_bound": 12, "unbound": 0, "unbound_hosts": [], "truncated": false}
```

`unbound_hosts` lists at most 100 hosts; `truncated` is true when there are
more.

`bind` refuses a reserved host, a host that is not one label under the suffix,
and an issuer not in `BUZZ_NIP_FI_ISSUERS`.

`unbind` works without `BUZZ_NIP_FI_PROVISION_BINDING`. It refuses to remove a
community's last issuer, because an empty community looks never-provisioned and
the next `backfill` would bind it again. To swap issuers, bind the new one and
then unbind the old one. To stop a community logging in, archive or delete it.
When the provisioning config is present and shows the host is not bindable (a
reserved host or one outside the suffix), `unbind` removes the last issuer too;
this is how to clear a reserved-host binding that blocks relay startup.

`backfill` never adds the default issuers beside an operator `bind`: both lock
the community row, and the backfill only inserts while the community still has
no binding.

## Lookup route

`GET /operator/communities/nip-fi-binding?host=<host>` is operator-signed and
returns `{"host": ..., "active": ..., "issuers": [...]}`. kgoose relies on this
contract:

- `host` is the host stored on the community row.
- Every lifecycle state answers 200. `active` is `false` once the community is
  archived or its deletion has started quiescing, including a tombstoned
  community; it stays `true` while a deletion is only requested.
- `issuers` is `[]` when `BUZZ_NIP_FI_PROVISION_BINDING` is unset, the host is
  not bindable, or nothing is bound. Only issuers in `BUZZ_NIP_FI_ISSUERS` are
  reported, in byte order.
- 404 means no community has this host; 400 means the host is malformed.

## Rollout

1. Deploy the relay with `BUZZ_NIP_FI_PROVISION_BINDING` set. New communities
   are bound at creation from then on.
2. Run `buzz-admin nip-fi backfill` with the relay's environment. Repeat it until
   it exits 0.
3. Do not turn on the database binding source in enforce mode while any
   bindable community is unbound: an unbound community fails closed.

## Database source runbook

`BUZZ_NIP_FI_COMMUNITY_SOURCE=database` reads communities from these bindings
instead of `BUZZ_NIP_FI_COMMUNITIES`. Move one mode at a time, and only move
forward when the step's go signals hold.

### Off

Set `BUZZ_NIP_FI_COMMUNITY_SOURCE=database` with `BUZZ_NIP_FI_MODE=off`. No
snapshot loads in `off`, but every `BUZZ_NIP_FI_RESOLVER_*` and
`BUZZ_NIP_FI_SNAPSHOT_*` value is validated, so a bad one fails this deploy.

- Go: the rollout completes, and `buzz-admin nip-fi backfill` exits 0.
- No-go: a pod fails config validation. Fix the named variable.

### Shadow

Set `BUZZ_NIP_FI_MODE=shadow`. Each pod now loads the snapshot before any
listener binds, refreshes it every 30 s, and records what enforce would decide
without refusing anything in communities whose effective policy is optional;
stored-Required and cohort communities still enforce. Shadow labels
database-source records `community="bound"` or `"unmapped"`, never a host.

- Go, held for at least a day of normal traffic:
  - `time() - buzz_nip_fi_binding_snapshot_loaded_timestamp_seconds` stays
    under 60 on every pod.
  - `buzz_nip_fi_binding_snapshot_load_failures_total` is flat.
  - `buzz_nip_fi_binding_snapshot_rows / buzz_nip_fi_binding_snapshot_max_rows`
    is under 0.5.
  - `buzz_nip_fi_resolver_miss_rejections_total` is flat.
  - The non-`admit` share of `buzz_nip_fi_shadow_total` is only what you expect
    to deny; `community="unmapped"` comes only from hosts you do not serve.
  - `stage="owner"` counts as would-deny: each is an agent enforce will refuse
    for its token owner.
- No-go: any of these fails. Stay in `shadow` with
  `BUZZ_NIP_FI_ENFORCE_PERCENT=0` and investigate; stored-Required
  communities stay required. Setting `mode=off` is an emergency action only:
  it suspends NIP-FI for stored-Required communities.

### Staged enforce

To enforce for a growing share of communities before switching the whole relay,
keep `BUZZ_NIP_FI_MODE=shadow` and set `BUZZ_NIP_FI_ENFORCE_PERCENT`, an integer
from 0 to 100 (default 0). It is read once at startup, so each change is a
rollout; a malformed or out-of-range value refuses startup.

- It acts only in `shadow`. In `off` it has no effect, and `enforce` ignores it
  because every community already enforces.
- A community stored as Optional enforces when its bucket is below the
  percentage. The bucket is the SHA-256 digest of the community UUID's 16
  RFC 4122 bytes, with the digest's first 8 bytes read as a big-endian `u64`,
  mod 100. The bucket never changes for a community, so raising the
  percentage only adds communities, and lowering it removes the most recently
  added ones.
- A community stored as Required enforces at any percentage.
- An enforcing community gets the same treatment as a stored-Required one:
  logins without valid evidence are refused, its NIP-11 document reports
  `requires_nip_fi: true`, and open sockets without valid evidence are closed.
  Its stored flag does not change.
- A required admission, stored Required or inside the cohort, is refused when
  the receiving pod holds an active deny that covers the assertion: one for
  the key without `revoke_through`, or one whose `revoke_through` is at or
  after the assertion's verified `iat`. This deny does not cover an assertion
  issued after the cutoff; other admission checks still apply. A revocation
  closes open connections only in `enforce`; in `shadow` an open connection
  stays until its deadline. Stored-Required communities already behave this
  way.
- Denies are stored in PostgreSQL (`nip_fi_disconnects`) and restored on
  restart. Healthy pods learn of new ones through best-effort Redis pub/sub
  and can miss one until their next restore, unless
  `BUZZ_NIP_FI_DENY_REREAD_INTERVAL_SECS` is set so that they reread
  PostgreSQL on a timer. See
  [Revocation during a deploy](#revocation-during-a-deploy).

Raise the percentage in steps, holding each one for normal traffic.

- Go: the shadow signals keep holding, the `nip-fi enforce deny` lines on log
  target `buzz_relay::nip_fi_enforce` are only what you expect to deny, and
  login 503s stay at their shadow baseline.
- No-go: set `BUZZ_NIP_FI_ENFORCE_PERCENT=0` and investigate.

A rollback is a full rollout too: pods run mixed percentages until it
finishes. There is no per-community exemption, so removing one community
means lowering the percentage to its bucket or below, which also drops every
community in a higher bucket.

### Enforce

Set `BUZZ_NIP_FI_MODE=enforce` and leave `BUZZ_NIP_FI_ENFORCE_PERCENT` at 100.
It has no effect in `enforce`. Follow
[Switching shadow → enforce](#switching-shadow--enforce) so shadow-accepted
disconnects carry over.
Watch the same signals, plus the rate of 503 responses on login.

- Go: the shadow signals keep holding, and 503s stay at their shadow baseline.
- No-go: logins return 503 or are refused unexpectedly. Set `mode=shadow` and
  lower `BUZZ_NIP_FI_ENFORCE_PERCENT` to the last known-good value. A mode-only
  rollback at 100 still requires every community: it restores only the staged
  revocation behavior, not optional admission. Stored-Required communities stay
  required either way. Never roll back with `mode=off`: `off` also turns off
  stored-Required enforcement. In the same rollout, unset
  `BUZZ_NIP_FI_ACCEPT_SHADOW_DISCONNECTS` or set it to `false`: `true` is
  invalid in `shadow` and the pods refuse to start.

  Shadow pods restore active denies from both stores. Those denies still
  reject admission for stored-Required and remaining cohort communities;
  optional communities only record the would-deny verdict. Shadow does not
  close existing sessions. When returning to `enforce`, set
  `BUZZ_NIP_FI_ACCEPT_SHADOW_DISCONNECTS=true` and follow
  [Switching shadow → enforce](#switching-shadow--enforce) again, measuring the
  bridge-retention interval from the latest shadow pods.

### Alerts

- Stale snapshot: `time() - buzz_nip_fi_binding_snapshot_loaded_timestamp_seconds > 120`,
  together with `absent(buzz_nip_fi_binding_snapshot_loaded_timestamp_seconds)`
  for a database-source pod.
- Near the row cap: `buzz_nip_fi_binding_snapshot_rows / buzz_nip_fi_binding_snapshot_max_rows > 0.8`.
  `buzz_nip_fi_binding_snapshot_rows` is the size of the last good load.
- Over the cap or too slow: any increase of
  `buzz_nip_fi_binding_snapshot_load_failures_total{reason=~"over_cap|timeout"}`.
- Live lookups shed: any increase of `buzz_nip_fi_resolver_miss_rejections_total`.

### When the snapshot is too big or too slow

A load fails when the snapshot has more rows than
`BUZZ_NIP_FI_SNAPSHOT_MAX_ROWS` or takes longer than
`BUZZ_NIP_FI_SNAPSHOT_REFRESH_TIMEOUT_MS`. Both get worse as communities are
added, so they usually arrive during normal growth, not at a deploy.

- New pods: the startup load fails and the process exits, so new pods
  crash-loop and a rollout stalls. Boot already fails when the database is
  unreachable; what this source adds is that snapshot size and load time can
  also fail it.
- Running pods: their refreshes fail but the last good snapshot keeps
  answering. Once it is 120 s old it is stale, and every login's host goes to
  a live lookup. Live lookups share `BUZZ_NIP_FI_RESOLVER_MAX_INFLIGHT` slots
  (8 by default). Concurrent logins for the same host share one lookup, and a
  login waits up to 50 ms for a free slot; how many are shed depends on login
  load across distinct hosts and on lookup latency. In enforce, a shed login
  gets 503 (`authorization_unavailable`). In shadow, a shed login for a
  stored-Required or cohort community also gets 503; for an optional
  community it is only recorded as a would-deny.

Ways out, in order:

1. Raise `BUZZ_NIP_FI_SNAPSHOT_MAX_ROWS` (up to 10,000,000) or
   `BUZZ_NIP_FI_SNAPSHOT_REFRESH_TIMEOUT_MS` (under 30,000), whichever the
   failure `reason` names, and roll out.
2. Emergency only, if that cannot land quickly: set `BUZZ_NIP_FI_MODE=off`.
   `off` loads no snapshot, so pods boot and admit as they did before NIP-FI,
   which suspends enforcement for stored-Required communities. `shadow` is
   not a way out because it loads the snapshot too. Coming from `enforce`,
   unset `BUZZ_NIP_FI_ACCEPT_SHADOW_DISCONNECTS` or set it to `false` in the
   same rollout: `true` is invalid outside `enforce` and the pods refuse to
   start.

## Revocation during a deploy

An accepted `POST /api/nip-fi/disconnect` is written to PostgreSQL
(`nip_fi_command_replays` and `nip_fi_disconnects`) before the relay answers
200, while Redis carries cross-pod pub/sub broadcasts only. A pod that starts,
or that loses its Redis subscription, restores every active entry from
PostgreSQL before it admits a NIP-FI assertion again. Until then it refuses
every assertion-bearing connection, so a key revoked just before a deploy
can't come back in on a fresh pod.

What this covers, and what it does not:

- **Upgrading from Redis-backed deny storage:** older relay builds stored active
  denies in Redis (`buzz:nip-fi:deny*`) rather than PostgreSQL. Before rolling
  out this release on an `enforce` or `shadow` fleet, check whether any live
  denies exist in Redis (`ZCOUNT buzz:nip-fi:deny:<sha256(iss)> (<now_ms> +inf`,
  plus `shadow-deny`). Repeat that `ZCOUNT` check after the last old pod
  terminates to catch any disconnect accepted by an old pod during the rolling
  update. If either check is non-zero, either copy those active entries into
  `nip_fi_disconnects` (`is_active = true`) or have the issuer re-push active
  disconnects once all pods are on the new build. Rolling back to a previous
  Redis-backed build drops denies recorded only in PostgreSQL; re-push active
  disconnects after any such rollback.
- **Covered:** pod restarts, Redis restarts, and a pod that loses its Redis
  subscription or falls behind on it. During a Redis outage, protected
  admission stays closed because pods cannot hear cross-pod broadcasts, while
  `POST /api/nip-fi/disconnect` still commits to PostgreSQL, closes local
  sessions, and returns `200`; remote pods restore and close their matching
  sessions once pub/sub reconnects.
- **A publication that never arrives:** pub/sub is best effort, and a pod
  whose subscription stays connected cannot tell that it missed a disconnect.
  What happens next depends on `BUZZ_NIP_FI_DENY_REREAD_INTERVAL_SECS`:
  - **Not set (the default):** not covered. The pod neither closes the
    target's open sessions nor refuses the target at its own admission check
    until its next restore.
  - **Set to a number of seconds, `5` to `86400`:** each restored pod rereads
    the active entries from PostgreSQL on a timer and applies any it does not
    hold: it closes the target's open sessions and refuses the target at
    admission from then on. The delay between two rereads is the configured
    value, shortened at random by up to 20% so pods do not read together,
    and it starts when a reread ends. A disconnect stored just after a
    reread has read its issuer waits for the rest of that reread, the delay,
    and the next reread's reads up to that issuer. So the pod still admits
    the target for up to the configured value plus the time two rereads
    take. A reread recovers only entries that are still active when it
    reads. A disconnect whose `until` had already passed when it was
    accepted is not stored as an active entry, and an entry whose `until`
    passes before the next successful reread is no longer returned: on a pod
    that missed either publication, the target's open sessions are not
    closed by a reread. Each reread is one query
    per configured issuer on every pod, and two on a shadow pod or one that
    sets `BUZZ_NIP_FI_ACCEPT_SHADOW_DISCONNECTS`, which read both the
    enforce and the shadow entries. Each query returns that issuer's active
    entries, so a shorter interval or a larger active set costs more
    database reads; `buzz_db_operation_duration_seconds` with
    `operation="load_active_nip_fi_denies"` counts the queries and times
    them. While a reread is reading, the pod keeps applying disconnects that
    arrive over pub/sub and still notices a lost subscription, so a slow
    database delays only the reread. PostgreSQL ends a query at the
    session's `statement_timeout` (`BUZZ_DB_STATEMENT_TIMEOUT_MS`, at most
    300 seconds); the pod itself gives up on a query that has not answered
    after 330 seconds, so a connection that has gone silent cannot stop the
    rereads. A value outside the range refuses startup. The setting is read
    at startup and logged once when the pod starts consuming disconnects.
  - **Reread metrics:** `buzz_nip_fi_deny_rereads_total` counts the rereads
    that ended, failed or not. While the setting is on it keeps rising on
    every restored pod, so alert when it stops.
    `buzz_nip_fi_deny_reread_applied_total` counts the entries a reread
    added or extended on the pod. A rising value usually means publications
    are being lost, so check Redis and
    `buzz_nip_fi_disconnect_propagation_failures_total`. It also rises with
    no lost publication when a stored `until` is later than the pod accepts,
    which is now plus the issuer's `skew_seconds` and
    `maximum_assertion_age_seconds`. The pod holds such an entry with
    `until` cut to that limit, the limit moves forward with the clock, and
    every reread extends the same entry and counts it again. This happens
    while a rollout lowers either value, or when the pod's clock is behind
    the clock of the pod that accepted the disconnect. A count that rises by
    the same amount at every reread, with no propagation failures, points to
    this.
- **A reread that fails:** `buzz_nip_fi_deny_reread_failures_total{reason}`
  increases. With `reason="store"` PostgreSQL could not be read, or a query
  did not answer within the 330 seconds above: the pod keeps the entries it
  has, keeps admitting, and tries again at the next reread, so a missed
  disconnect stays missed for as long as the reads fail. With
  `reason="unreadable"` or `reason="capacity"` the reread found an entry the
  pod could not decode or hold: the pod closes admission and restores, as
  described in the next items. It closes admission when it finds that entry,
  before it reads the next issuer or store, so a slow read cannot leave the
  target admitted meanwhile; the counter increases and the restore begins
  when the reread's remaining reads end, each within the 330 seconds above.
  Closed admission is not limited to that entry's issuer or target: the pod
  refuses assertion-bearing connections for every configured issuer until a
  restore succeeds. Every pod that rereads finds the same stored entry, so
  with the setting on, one unreadable row or one entry that does not fit
  closes admission on each of them at its next reread, and keeps it closed
  until the row is repaired or the entries fit. Without the setting, a pod
  finds such an entry only when it restores, or when an entry that does not
  fit reaches it over pub/sub.
- **Redis or PostgreSQL down at startup:** if Redis is completely unreachable
  at boot, the relay exits before it binds, and the process supervisor restarts
  it. If the restore query from PostgreSQL fails, or does not answer within
  330 seconds, the pod runs and refuses assertion-bearing connections with
  `503` (authorization unavailable) until it has restored. Watch
  `buzz_nip_fi_deny_restore_failures_total{reason}`.
- **Unreadable deny record:** `reason="unreadable"` means PostgreSQL answered
  but an active row could not be decoded (for example, an out-of-range
  `until_secs` or `revoke_through` timestamp written outside the relay). The
  pod still applies the issuer's other records and closes their sessions, but
  stays closed until the bad row in `nip_fi_disconnects` is corrected or
  removed. The warning log names the record; the pod retries restore on its
  own. A new active disconnect merging over an unreadable stored cutoff also
  fails with `503` until that row is repaired.
- **Deny set over capacity on a pod:** if a revocation this pod receives does
  not fit its `deny_set_capacity`, the pod closes admission the same way and
  restores until its active entries fit. This needs no bad row. PostgreSQL
  applies `deny_set_capacity` to an issuer's enforce entries and to its
  shadow entries separately, while a shadow pod, or one that sets
  `BUZZ_NIP_FI_ACCEPT_SHADOW_DISCONNECTS`, holds both in one map of that
  size per issuer. Before setting
  `BUZZ_NIP_FI_DENY_REREAD_INTERVAL_SECS` on such pods, check that each
  issuer's active enforce and shadow targets together fit
  `deny_set_capacity` (see [Capacity](#capacity)). An entry that does not
  fit closes admission on a pod that receives it over pub/sub or restores;
  with the setting on it also closes admission, at the next reread, on
  every pod that missed it.

### Disconnect responses

- `403` is a replay: this command's `jti` was already used (stored in
  `nip_fi_command_replays`).
- `503 deny set full` means the issuer's active deny set (`deny_set_capacity`)
  or unexpired retained historical disconnect ceiling
  (`BUZZ_NIP_FI_MAX_RETAINED_DISCONNECT_RECORDS_PER_ISSUER`, default `50000`,
  counting only rows with `retain_until_secs > now`) is full. Nothing was
  recorded, so the same command can be retried.
- `503 authorization unavailable` after a PostgreSQL error means the outcome
  is unknown. If PostgreSQL committed before the reply was lost, the deny is
  already stored and its `jti` is used up, so a retry returns `403`. Send a
  freshly signed command to get a `200`.

### Capacity

`deny_set_capacity` applies to each issuer's active rows across all pods, not
per pod. `BUZZ_NIP_FI_MAX_RETAINED_DISCONNECT_RECORDS_PER_ISSUER` (default
`50000`) independently caps unexpired retained historical (`is_active = false`
and `retain_until_secs > now`) rows per `(mode, issuer)`; expired active rows
are demoted in place and past-`until` disconnects insert historical rows for
deferred-action fencing without touching active rows or `deny_set_capacity`. A
single-leader background pruner removes expired replays and expired historical
rows once `retain_until_secs` elapses and no pending deferred action depends on
them.

If a restore doesn't fit a pod's map, the pod stays closed and
`buzz_nip_fi_deny_restore_failures_total{reason="capacity"}` increases. This
can happen during the shadow → enforce switch below, when an enforce pod
restores both namespaces. To recover, either:

- raise `deny_set_capacity` to at least the sum of the issuer's live entries
  and roll out; or
- wait for entries to expire (at most one assertion lifetime). The pod retries
  the restore on its own.

Count live active entries per `(mode, issuer)` in PostgreSQL with:

```sql
SELECT mode, issuer, COUNT(*)
FROM nip_fi_disconnects
WHERE is_active
  AND (until_secs, until_nanos) > (FLOOR(EXTRACT(EPOCH FROM clock_timestamp()))::bigint, 0)
GROUP BY mode, issuer;
```

### Switching shadow → enforce

Shadow pods write their accepts under `mode = 'shadow'` in
`nip_fi_command_replays` and `nip_fi_disconnects`, and enforce pods normally
read only `mode = 'enforce'`. For the deploy that switches modes, the bridge
setting `BUZZ_NIP_FI_ACCEPT_SHADOW_DISCONNECTS=true` makes enforce pods also
subscribe to the shadow pub/sub channel and restore `mode = 'shadow'` rows.
It gives disconnects accepted by shadow pods real effect on enforce pods, so
keep the issuer configuration identical across the switch.

Let `L` be the largest `maximum_assertion_age_seconds + skew_seconds` across
configured issuers.

1. Deploy this relay version while still in `shadow`.
2. Wait until the last pod of the previous version has been gone for at least
   `L`. Older versions stored accepts in Redis (or memory), so this wait lets
   those expire before anything relies on PostgreSQL alone.
3. Deploy `BUZZ_NIP_FI_MODE=enforce` with
   `BUZZ_NIP_FI_ACCEPT_SHADOW_DISCONNECTS=true`.
4. Keep the setting until all hold:
   - the last shadow pod has been gone for at least `L`;
   - active `mode = 'shadow'` count in `nip_fi_disconnects` is `0` for every
     configured issuer;
   - no enabled grant admission is still fenced by a `mode = 'shadow'`
     disconnect. Without the setting, placement and the grant sweep read only
     `mode = 'enforce'`, so such a grant would authorize placement again. The
     sweep disables these while the setting is on; wait for this count to
     reach `0`:

     ```sql
     SELECT COUNT(DISTINCT a.event_id)
     FROM agent_grant_admissions a
     JOIN nip_fi_disconnects d
       ON d.mode = 'shadow' AND a.issuer = d.issuer AND a.owner = d.target_pubkey
      AND (d.revoke_through IS NULL OR (a.iat_secs, a.iat_nanos) <= (d.revoke_through, 0))
      AND ((a.admitted_at_secs, a.admitted_at_nanos) <= (d.recorded_at_secs, d.recorded_at_nanos)
        OR (a.admitted_at_secs, a.admitted_at_nanos) < (d.until_secs, d.until_nanos))
     WHERE NOT a.disabled;
     ```
5. Deploy without the setting.

## Assertion policy ID change

This release changes every verified assertion's policy ID once, on purpose.
The base ID (`derive_assertion_policy_id` in `crates/buzz-auth/src/nip_fi/config.rs`)
no longer hashes the configured community audiences. The ID carried on a
verified assertion is now `IssuerPolicy::id_for_community`: a hash of that base
and the one community audience the request resolved to. The issuer is still
committed through the base.

Policy IDs from earlier releases therefore do not match. Inside the relay the ID
is only carried on the verified assertion and never compared with a stored ID, so
admission is unaffected. Anything outside the relay that recorded old policy IDs,
such as dashboards, log queries or allow-lists, should expect new values after
the upgrade.

## Send Later (NIP-SL) and NIP-FI deferred actions

### Settings and feature flags

- **Process prerequisite:** `RELAY_PRIVATE_KEY` must be configured so the relay
  advertises a stable NIP-11 `self` key for signing `kind:30361` status events.
  Without it, Send Later stays disabled on that pod.
- **`buzz.relay.scheduled-sends.enabled`** (per-community boolean feature flag,
  default `false`): enables releasing pending sends and serving the NIP-11
  `"nip-sl"` extension descriptor (`accepting: false` unless `accepting` is also
  on).
- **`buzz.relay.scheduled-sends.accepting`** (per-community boolean feature
  flag, default `false`): implies `enabled` and accepts new `kind:30360`
  schedules and edits (`accepting: true`). Turning `accepting` off while
  keeping `enabled` on drains existing pending sends without accepting new ones.
- **`BUZZ_NIP_FI_MAX_RETAINED_DISCONNECT_RECORDS_PER_ISSUER`** (default
  `50000`): caps unexpired retained historical (`is_active = false` and
  `retain_until_secs > now`) rows in `nip_fi_disconnects` per `(mode, issuer)`
  so expired history waiting for the pruner never causes a `503 deny set full`.
  The sweep-gated pruner keeps each disconnect row until
  `ceil(max(recorded_at, until)) + max(L, 60s) + drift` and thereafter only
  while a pending `scheduled_sends` row it fences remains in a non-tombstoned
  community.
- **Shadow → enforce bridge uniformity:** keep
  `BUZZ_NIP_FI_ACCEPT_SHADOW_DISCONNECTS` uniform across the fleet during the
  shadow → enforce switch so the scheduled-send release leader evaluates the
  same disconnect namespaces (`enforce` + `shadow`) as pods accepting new
  schedules.
- **Session leader TCP keepalives:** `Db::try_lock_session_leader` sets
  per-session `tcp_keepalives_idle = 15`, `tcp_keepalives_interval = 5`, and
  `tcp_keepalives_count = 3` (~30 s dead-peer detection) on the detached lock
  connection. This applies to every `SessionLeader` on the relay (scheduled-send
  release, search indexer, storage-usage delivery, usage metrics, and NIP-FI
  store pruner).

### Rollout order

1. Ensure community-deletion skip support for unlisted `community_id` tables
   (PR #10074) is deployed on every deletion executor before applying migration
   `0117_scheduled_sends.sql`.
2. Deploy the PostgreSQL NIP-FI disconnect store release (migration
   `0114_nip_fi_disconnects.sql`) fleet-wide so every pod answering
   `POST /api/nip-fi/disconnect` writes durable records to `nip_fi_disconnects`.
3. Apply `0117_scheduled_sends.sql` and deploy the NIP-SL relay build to every
   pod before enabling either Send Later feature flag.
4. Enable `buzz.relay.scheduled-sends.accepting` (or `enabled`) per community.

### Config-off vs. binary rollback

- **Turning Send Later off by config is safe:** setting both
  `buzz.relay.scheduled-sends.accepting` and `buzz.relay.scheduled-sends.enabled`
  to `false` (or a feature-flag service outage) stops new schedules and pauses
  releases while keeping `nip_fi_disconnects` enforcement and author cancels
  working. Sends whose `[T, T + release_window]` elapses while Send Later is off
  are not released and end as `missed` once `T + release_window` has passed
  (without waiting for Send Later to be re-enabled).
- **Binary rollback below the NIP-FI Postgres disconnect / NIP-SL floor is NOT
  safe while sends are pending:** processes that do not enforce NIP-FI deferred
  actions MUST NOT run against storage holding pending rows in
  `scheduled_sends` (a pre-PR build answering `POST /api/nip-fi/disconnect`
  would not write `nip_fi_disconnects`, or a pre-PR deletion executor would skip
  `scheduled_sends`). To stop Send Later quickly during an incident, turn the
  feature flags off rather than rolling back the relay binary.

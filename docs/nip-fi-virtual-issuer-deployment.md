# NIP-FI virtual issuer deployment

The [virtual issuer](nips/NIP-FI.md#relay-virtual-issuer) lets a community
admit listed Nostr keys, and agents those keys attest, without an external
identity provider. The operator controls a per-community switch, and the
community's owners and admins manage the key list. The switch is off and the
list is empty by default. Neither state permits virtual sign-in.

Set `BUZZ_NIP_FI_VIRTUAL_ISSUER=true` and restart every relay replica
before enabling any community. The default is false. With the setting off,
the relay refuses virtual sign-in, community enables and key additions.
Virtual scheduled sends wait within their existing release window. Stored
switches and grants survive restart and can take effect again on opt-in.
Disable communities and remove keys before shutdown for permanent revocation.
During a rolling restart, old replicas can still admit clients and release sends.

This guide covers turning the feature on, turning it off, and rolling back a
relay release that has served it.

## Why the order matters

Migration `20261215160634_nip_fi_virtual_allowlist.sql` adds a community
switch, a sequence, the `nip_fi_virtual_grants` and
`nip_fi_virtual_replays` tables, and a nullable `virtual_grant_generation`
column on both `scheduled_sends` and `agent_grant_admissions`. Separate
bounded migrations `20261215160635_index_scheduled_sends_virtual_grant.sql`
and `20261215160636_index_agent_grant_admissions_virtual_grant.sql` add
the partial indexes on those two tables. Earlier relays ignore the new
columns, tables, and indexes.

Earlier releases cannot enforce virtual grants, though:

- An earlier relay elected to lead scheduled release can publish a
  pending send admitted by a virtual key without checking whether its grant
  is still current. Any relay pod can become leader.
- An earlier community deletion executor skips the two new tables, so it
  leaves their rows behind when it deletes a community.

On a first deployment, virtual records appear only after a community is
switched on. Keep virtual sign-in off for all active communities while any
older release can run against the database.

## Turn it on

1. Apply the migrations, by auto-migration or out of band
   ([database rules](database.md#5-every-schema-change-is-backward-compatible-with-the-running-app)).
   Each partial-index migration (`20261215160635` and `20261215160636`)
   bounds its lock wait (`1s`) and statement time (`5s`) per
   [Rule 6](database.md#6-bound-every-lock-and-statement). On a populated
   deployment applying migrations out of band, apply
   `20261215160634_nip_fi_virtual_allowlist.sql` first, prebuild both
   indexes concurrently outside a transaction (following the verification
   and failed-build recovery procedure in
   [thread-window-deployment.md](thread-window-deployment.md)), and then
   apply `20261215160635` and `20261215160636`, which verify the catalog
   shape without retaking a write-conflicting `ShareLock`:

   ```sql
   CREATE INDEX CONCURRENTLY idx_scheduled_sends_pending_virtual_grant
       ON public.scheduled_sends (community_id, author, schedule_id)
       WHERE state = 'pending' AND virtual_grant_generation IS NOT NULL;

   CREATE INDEX CONCURRENTLY idx_agent_grant_admissions_active_virtual_grant
       ON public.agent_grant_admissions (community_id, event_id)
       WHERE NOT disabled AND virtual_grant_generation IS NOT NULL;
   ```
2. Upgrade every relay pod and every community deletion executor, including
   the `buzz-admin deletions drain` job and any drain job pinned to its own
   image ([community deletion](operator-community-deletion.md)). Leave every
   active community's switch off during the rollout.
3. Confirm that no older relay or executor can still run, and that every
   active community's switch is still off. The count must be zero.

   ```sql
   SELECT count(*) FROM communities
   WHERE nip_fi_allowlist_enabled AND archived_at IS NULL
     AND deleted_at IS NULL AND deletion_state = 'active';
   ```

4. Configure NIP-FI. The virtual issuer can run beside external JWT issuers,
   or alone. For a Buzz deployment enforcing only the virtual issuer, set
   `BUZZ_NIP_FI_MODE=enforce`, `BUZZ_NIP_FI_COMMUNITY_SOURCE=database`,
   `BUZZ_NIP_FI_ISSUERS=[]`, and a positive finite
   `BUZZ_NIP_FI_MAX_CONNECTION_LIFETIME_SECS`. An empty issuer array is an
   explicit startup choice and authorizes no JWT issuer; missing, blank, or
   malformed issuer settings remain configuration errors. Access still
   requires the community's enablement and allowlist. Virtual-issuer
   huddle audio shares fresh primary reads among frames already waiting
   in the same community. A forwarding simulation with 25 peers, three
   speakers and a 5 ms read delay delivered all 3,600 frame copies.
   It excluded sockets and real SQL. With 25 synchronized speakers, the
   eight-slot queue dropped 20,000 of 30,000 copies. Production capacity
   remains unmeasured. Check frame loss, primary pool wait time and
   ordinary request latency under representative load before enabling
   busy communities. The pool size is set by `BUZZ_DB_POOL_SIZE`.
5. Switch a community on with a NIP-98 signed
   `POST /operator/communities/nip-fi-allowlist` from the deployment operator:

   ```json
   {
     "community_id": "c9acf9a6-37d5-4af1-8df9-92a165637b01",
     "expected_host": "team.communities.example.org",
     "enabled": true
   }
   ```

   A community owner or admin then adds keys with signed kind `9037`
   commands ([allowlist management](nips/NIP-FI.md#allowlist-management)).
   If the community has a JWT binding, include a current Bearer assertion
   for the NIP-98 signer on both reads and edits. A virtual assertion
   cannot substitute for it. Communities without a binding can bootstrap
   with signed requests alone.
   A list holds at most 4,096 keys. Adding a new key to a full list returns
   `409 allowlist_full`; remove a key first.
6. Check it. A signed `GET` to the operator path with the same
   `community_id` and `expected_host` query parameters returns
   `"enabled": true`. The owner's signed `GET /api/nip-fi/allowlist` lists
   the key. A request with that key's assertion is admitted. After a kind
   `9038` removal, its next request is refused with `403`.

## Turn it off

Send the same operator request with `"enabled": false`. The change is in
force once it commits: the next request, live operation and scheduled release
under the community's grants is refused on every pod, and open sockets close
asynchronously. The key list is preserved. Peers learn of a switch-off or a
removal from one message on the main NIP-FI disconnect channel, in every
mode. After a Redis reconnect or message lag, the pod schedules a rescan
with up to five seconds of jitter. Regular scans wait 24 to 30 seconds
with jitter between attempts. Failed database reads retry with jitter on
a base delay that doubles from one to 30 seconds. At startup, a pod whose
first subscription attempt fails rescans once it subscribes; when the
first attempt succeeds, a notification published before confirmation
reaches that pod only through its regular poll. Database delays and
retries can extend these intervals.
Switching back on creates fresh grants, so
earlier sessions and pending sends stay refused.

Each list edit deletes its own community's expired replay receipts. In
`shadow` and `enforce` mode the store pruner also deletes them fleet-wide.
In an `off`-only fleet, expired receipts can remain in a dormant community
until its next successful list edit.

To revoke one key, have an owner or admin send a kind `9038` command for it.

## Roll back

Roll back below this release only after the database holds no work that an
earlier release would misread.

1. With this release still serving, switch off each active community
   returned by this query.

   ```sql
   SELECT id, host FROM communities
   WHERE nip_fi_allowlist_enabled AND archived_at IS NULL
     AND deleted_at IS NULL AND deletion_state = 'active';
   ```

   The operator endpoint only updates active communities. Archived communities
   can retain an enabled switch. Keep them inactive throughout the rollback
   and check their settings before restoring service on an upgraded fleet.

2. Confirm that the query above returns no rows. Keep scheduled release
   running on upgraded workers. In every mode, including `off`, workers
   sweep pending sends whose grants have been retired. Inactive
   communities may need separate cleanup. If any pending virtual sends remain, keep the
   upgraded workers in place and resolve those rows through the community's
   lifecycle procedure before proceeding. This count must be zero across
   **all** communities.

   ```sql
   SELECT count(*) FROM scheduled_sends
   WHERE state = 'pending' AND virtual_grant_generation IS NOT NULL;
   ```

3. Confirm that no active agent admissions still depend on virtual grants.
   Earlier relays cannot check the captured generation. The grant maintenance
   worker starts only in `shadow` or `enforce` mode. Keep an upgraded
   relay in one of those modes until this count reaches zero. If the
   fleet runs only in `off` mode and the count is positive, postpone
   rollback until an upgraded worker has disabled those admissions.

   ```sql
   SELECT count(*) FROM agent_grant_admissions
   WHERE NOT disabled AND virtual_grant_generation IS NOT NULL;
   ```

4. Keep this release on every community deletion executor, or suspend the
   executors, while either new table has rows. An earlier executor leaves
   them behind when it deletes a community
   ([tenant-owned tables](database.md#checklist-adding-a-tenant-owned-community_id-table)).
   The rows grant nothing to an earlier relay.
5. Roll back the relay. Leave the schema in place: earlier relays ignore it.
   With auto-migration on, an earlier binary refuses a database that has
   migrations it does not know
   ([database rules](database.md#5-every-schema-change-is-backward-compatible-with-the-running-app)),
   so set `BUZZ_AUTO_MIGRATE=false` on the older relay before starting it.

After upgrading again, recheck the active community count before enabling
virtual sign-in. Communities switched off during rollback retain their
lists and get fresh grants when switched back on.

## Offboard a community member

Revoke the member's identity provider access and remove their community
administration rights. A JWT disconnect does not revoke virtual grants.
Have a remaining owner or admin review the list and remove every key the
departing member controlled or added for their own use with kind `9038`.
Check the list again before considering offboarding complete. If key
ownership is uncertain, [turn the list off](#turn-it-off) during review.

# Channel-wide recipient evidence rollout

`event_channel_mentions` records who a channel-wide message addressed at
acceptance. It has no read or mute state. `event_mentions` remains the direct
`p`-tag index; existing search, CLI, mobile and push consumers do not adopt
channel-wide evidence automatically.

Apply the schema before enabling any writer. Upgrade every community deletion
executor (including separately pinned drain jobs) to a version whose scoped
catalog and purge list include the table. Account and content deletion also
need the new recipient cleanup. Rollback targets must retain this cleanup
support while evidence exists; an older executor that skips the table is not
a safe rollback target. Follow the tenant-table rollout in `database.md`.

The snapshot writer and evidence capability must stay disabled until every
accepting node supports the transaction path, including internal/workflow
publication and scheduled release. Enable them using one deployment-wide
configuration change after the fleet is upgraded. A node-local schema check
cannot establish readiness. There is no historical backfill: current
membership cannot prove who belonged at acceptance.

The evidence store is independent of encrypted client read and mute settings.
Clients project those settings themselves; HTTP personal-read floors and mute
must not filter the evidence. Phone push and a read-state migration are outside
this change.

Set `BUZZ_CHANNEL_MENTIONS_ENABLED=true` uniformly only after the upgrade gate
above. It defaults to false. The two shared event insertion paths take the
channel membership lock before writing the message, then insert the complete
recipient set in the same admitted transaction. Failure rolls back acceptance.
Duplicates never resnapshot; a scheduled instruction creates no recipients
until its signed message is released. There is no recipient limit.

Recipients are active readable channel members with a user record, excluding
the author, bot and writer roles, deactivated users and registered agent owners'
agents. The sender's “Alerts N people” display is an estimate based on known
profiles, not the relay's authoritative recipient list.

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

Solo streams labelled `buzz.solo` never create recipient snapshots, including
when an old event is replayed after conversion to a regular channel. Workflow
owner attribution is not a personal mention; an additional ordinary `p` tag is.

Recipients are active readable channel members with a user record, excluding
the author, bot and writer roles, deactivated users and registered agent owners'
agents. The sender's “Alerts N people” display is an estimate based on known
profiles, not the relay's authoritative recipient list.

## Opt-in recipient evidence API

NIP-11 lists `buzz-v1-channel-mentions` in `supported_extensions`, beside the
`buzz_v1` descriptor, only with the fleet switch enabled. Clients request
`GET /buzz/v1/me/mentions?include_channel_mentions=true&limit=100`, authenticated
with the existing NIP-98 contract. This opt-in response contains `rows` and
`next`, without server unread counts, read floors, or mute state. Existing
requests keep their original shape and behavior. `unread=true` is rejected for
evidence reads, and cursors cannot be reused across the two modes.

Each row has `kind: "mention"`, signed event `id`, `channel_id`, optional
`root_id`, arrival time `at`, and `mention_kind: "direct" | "channel"`.
Channel recipients carry `audience: "people"`. Signed direct addressing wins
without waiting for the asynchronous direct index, while the snapshot remains
stored. Events are deduplicated before pagination. Current readable membership
and source availability are checked at read time; the endpoint grants no access.

A read scans at most 2,000 candidates from each recipient index and has a
three-second statement budget. An empty page with `next` is not exhaustion.
Clients retain that cursor, bound their fetch work, and offer continuation when
local mute filtering makes pages sparse. Unmute revisits earlier pages. They
verify signed events and use their existing encrypted read projection. Activity
badges retain conversation units. Historical evidence is never live-alert proof.

The mobile activity provider, CLI, ordinary `#p` queries, search and push enqueue
remain non-adopters. This does not migrate their read-state contracts or expand
synthetic personal recipients.

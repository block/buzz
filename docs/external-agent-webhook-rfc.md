# RFC: Community-managed application agents

**Decision for Buzz maintainers.** Should a community be able to register an
externally hosted application agent once and let designated members use it
alongside their personal agents? [Issue #9220](https://github.com/block/buzz/issues/9220)
tracks the use case and alternatives.

## Why this fits Buzz

The [Buzz vision](../VISION.md) puts conversations and their access rules in
the community. The [remote-agent vision](../VISION_REMOTE_AGENTS.md) ties an
agent's identity to its key, so the same agent can run on a different host.

A purchasing department could register one agent for supplier queries.
From desktop, web or mobile, each authorized buyer could find it in Agents
or New message, start and resume separate private chats for two suppliers,
and mention the same agent in a purchasing channel. A colleague in that
channel could read the answer without permission to run a query.

The service would handle reasoning and tool calls even with every desktop
closed. Buyers could use only approved operations, without access to the
host machine, the agent's signing key or the service credentials.

## Proposed access model

| Permission | What it would allow |
| --- | --- |
| Discover | See the agent in the community directory and conversation pickers. |
| Use | Start or resume a private session, or invoke the agent in a conversation where both caller and agent are admitted. Inviting the agent still requires separate permission. |
| Manage | Configure the service and hand responsibility to another operator while preserving the agent's identity. |
| Grant or revoke access | Decide who has each permission, from one member to a group or the whole community. |

Buzz separates [owner attestation](nips/NIP-OA.md) from [relay admission](nips/NIP-AA.md).
Under [NIP-OA delegation (#10212)](https://github.com/block/buzz/pull/10212),
the recorded owner can sign group grants (kind `30181`). `admin` includes `use`.
The relay checks `admin` for delegated channel invites and removals. Hosts
relying on a role must verify the owner's current grant and live group roster.
Delegation leaves ownership and existing sessions unchanged.

The relay would enforce discovery permissions. The host would check the
caller's rights and conversation membership before acting and again before
publishing a delayed reply. Each private session would keep its own context.
Replies could use only information authorized for the whole audience.

## Requested maintainer decision

Which permissions above should follow from `use` and `admin`? Can groups
cover both individual and community-wide access? If the `admin` group
changes, who may configure the runtime or grant and revoke access?

Could non-owners use separate Solo chats where policy permits? Under the
[proposed information flow rules](https://github.com/block/buzz/blob/main/VISION_INFORMATION_FLOW.md),
a cleared agent could not reply in an ordinary DM with a non-owner.

When a member loses permission to use an agent, should Buzz close their existing
private sessions, keep them available as read-only history, or allow a handover?
If handover is supported, who may authorize access to the private history?

If maintainers support this model, a follow-up can define the smallest
open contract an independent runtime would need to implement.

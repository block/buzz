# Agent role grant deployment

An agent's recorded owner can delegate the agent's `admin` or `use` role to a
group with an owner-signed kind `30181` grant
([NIP-OA, Delegation](nips/NIP-OA.md#delegation)). The relay stores grants as
ordinary addressable events, so there is no table or migration.

The relay enforces one thing for a grant: owners, admins and members (not
guests or writers) of the roster of the group holding an agent's active `admin` grant can place an `owner_only` agent in
channels and remove it from channels they belong to
(`crates/buzz-db/src/store/agent_grant.rs`, `lock_agent_admin_grants`), while
the grant's owner is still admitted to the community and not banned. The
relay does not decide who may delegate, and does not enforce `use`; the
agent's host does.

Under `BUZZ_REQUIRE_RELAY_MEMBERSHIP`, or in a members-only community, the
owner is admitted only as a relay member. The relay copies the setting into
`DbConfig::require_relay_membership`, and every writer connection carries it as
the `buzz.require_relay_membership` session setting, which the lookup reads.

## The switch

`BUZZ_AGENT_BINDINGS` controls whether the relay accepts new active grants
(`crates/buzz-relay/src/handlers/agent_grant.rs`). The default is off.

While it is off:

- An active grant is refused with
  `invalid: kind 30181: new agent role grants are disabled on this relay`.
- A retirement is still checked and stored. Retirement is the only way to
  revoke a grant; the relay refuses NIP-09 deletions of kind `30181`.
- Grants stored while it was on keep working until their owner retires them.
  Turning the flag off stops new delegation; it does not undo existing grants.

## Turn it on

1. Upgrade every serving relay to a release with kind `30181` support. Leave
   `BUZZ_AGENT_BINDINGS` unset during the rollout. An older release refuses
   kind `30181` as an unknown kind and never reads grants.
2. Set `BUZZ_AGENT_BINDINGS=true` on every relay.
3. Check it: as an agent's owner, grant `admin` to a test group. A roster
   member adds the `owner_only` agent to a channel and removes it. Retire the
   grant, and the next add by that member is refused.

## Turn it off or roll back

- **Stop new grants:** unset `BUZZ_AGENT_BINDINGS`. Existing grants keep
  working until owners retire them.
- **Roll back a release:** an older release ignores stored grants, so admin
  groups lose placement. The grant events stay, and they take effect again
  if the relay is upgraded later, unless their owners retire them first.


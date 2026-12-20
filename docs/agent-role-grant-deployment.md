# Agent role grant deployment

An agent's recorded owner can delegate the agent's `admin` or `use` role to a
group with an owner-signed kind `30181` grant
([NIP-OA, Delegation](nips/NIP-OA.md#delegation)). The relay stores grants as
ordinary addressable events. It stores verified NIP-FI admission metadata for
active `admin` grants in `agent_grant_admissions`.

Owners, admins and members of the group holding an active `admin` grant may
add an `owner_only` agent to eligible channels and remove it from channels they
belong to. The relay checks the grant signer against the agent's recorded
owner and applies the owner's ban, membership, allowlist and NIP-FI checks.
The agent's host enforces the `use` role.

Under `BUZZ_REQUIRE_RELAY_MEMBERSHIP`, or in a members-only community, the
owner must be a relay member. Under `BUZZ_PUBKEY_ALLOWLIST`, the owner also
needs an allowlist entry. A NIP-FI disconnect that fences the admission used to
publish a grant durably disables that revision for relay placement and
removal. The owner can publish a new active grant under an eligible admission
to restore delegation. The NIP-FI maintenance leader records disables and
retains disconnect records until affected grants have been swept.

Once a community's effective mode enforces NIP-FI, an `admin` grant published
without NIP-FI stops authorizing placement and removal. This can happen when
the relay enters enforce mode or when a shadow-mode community requires NIP-FI
through its stored policy or the `BUZZ_NIP_FI_ENFORCE_PERCENT` rollout. An
owner can restore delegation by publishing a new grant from a NIP-FI session,
at most one per affected agent in that community. The current grant can still
be retired.

## The switch

`BUZZ_AGENT_BINDINGS` controls whether the relay accepts new active grants
(`crates/buzz-relay/src/handlers/agent_grant.rs`). The default is off.

While it is off:

- An active grant is refused with
  `invalid: kind 30181: new agent role grants are disabled on this relay`.
- A retirement is still checked and stored. Retirement is the only way to
  revoke a grant; the relay refuses NIP-09 deletions of kind `30181`.
- Grants stored while it was on continue to grant placement while they pass the
  normal checks.

## Turn it on

1. Apply the `agent_grant_admissions` migration and upgrade every serving
   relay and account or community deletion executor before enabling grant writes. Leave
   `BUZZ_AGENT_BINDINGS` unset during the rollout. Every process that prunes
   NIP-FI disconnect records must retain them for fenced grants.
2. Set `BUZZ_AGENT_BINDINGS=true` on every relay.
3. Check it: as an agent's owner, grant `admin` to a test group. A roster
   member adds the `owner_only` agent to a channel and removes it. Retire the
   grant, and the next add by that member is refused.

## Turn it off or roll back

- **Stop new grants** by unsetting `BUZZ_AGENT_BINDINGS`. Existing grants
  continue to follow the normal placement rules.
- **Roll back** with upgraded NIP-FI pruners and account and community deletion
  executors, or suspend the older ones while grant admission rows exist. An
  older pruner can delete a disconnect record before the sweep disables the
  grant. That grant could give placement again when you upgrade. Older
  deletion executors can leave grant admission rows behind.


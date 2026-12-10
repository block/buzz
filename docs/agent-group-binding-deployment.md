# Agent group binding deployment

An agent's recorded owner can delegate the agent's `admin` or `use` role to a
group ([NIP-OA, Delegation](nips/NIP-OA.md#delegation)). The relay stores each
binding in `agent_group_bindings` (migration
`20261209180420_agent_group_bindings.sql`), and serves `POST /agent-bindings`
only when `BUZZ_AGENT_BINDINGS=true`. The default is off, and while it is off
the route answers 404.

A binding never changes who owns the agent or who may connect. It is a record
that the agent's host reads to decide what a group may do with the agent.

Keep the flag off in production until the relay can limit which owner keys
may delegate. Today any recorded owner can bind its agent to any live group in
its community.

While bindings are on, the relay's NIP-11 document lists
`buzz-agent-delegation` in `supported_extensions`. Clients offer shared agents
only where it does.

## Why the order matters

A group archive, restore or delete moves the group's bindings in the same
transaction. A relay release from before this table ignores it: an archive it
serves leaves the group's bindings active, and a delete leaves them live. A
deletion executor from before the table leaves its rows behind (see the
tenant-table rules in [database.md](database.md)).

## Turn it on

1. Apply the migration before or with the first release that has the table.
2. Upgrade every deletion executor that can run, including any drain job
   pinned to its own image, to a release that lists `agent_group_bindings`.
   Or suspend the executors and wait until no run is in flight.
3. Upgrade every serving relay to a release that has the table. Leave
   `BUZZ_AGENT_BINDINGS` unset during the rollout, so a mixed fleet writes no
   binding.
4. Set `BUZZ_AGENT_BINDINGS=true` on every relay.
5. Check it: bind both roles of one agent, archive and restore the group and
   confirm the receipts go `suspended` and back to `active`, then delete a
   test community that has a binding and confirm the row is gone.

## Turn it off or roll back

- **Stop new bindings:** unset `BUZZ_AGENT_BINDINGS`. Existing bindings and
  their receipts stay, and group archive, restore and delete still move them.
- **Roll back a release while no binding exists:** safe. Keep the table.
- **Roll back a release once any binding exists:** an older release ignores
  the bindings, as above, so receipts can go stale. Retire the bindings first
  or accept that. To check whether any binding exists:

  ```sql
  SELECT community_id, count(*) FROM agent_group_bindings GROUP BY 1;
  ```

- **Never drop the table** while a deletion executor that can run lists it.

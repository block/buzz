# Agent group binding deployment

A group can own an agent key ([NIP-OA, Group Ownership](nips/NIP-OA.md#group-ownership)).
The relay stores each binding in `agent_group_bindings` (migration
`0117_agent_group_bindings.sql`), and serves new bindings at
`POST /agent-bindings` only when `BUZZ_AGENT_BINDINGS=true`. The default is
off, and while it is off the route answers 404.

## Why the order matters

The binding is enforced by every writer that reads the table:

- The personal owner writer refuses a bound key (`user.rs`, shared by direct
  links and invite claims).
- The group roster writer allows a bound key only as a guest
  (`put_members_on` in `channel_members.rs`).
- A group archive, restore or delete moves the group's bindings.

A relay release from before this table ignores it. If that release serves
while a binding exists, it can give the bound key a personal owner, or put it
in a group as a member, admin or owner. A deletion executor from before the
table leaves its rows behind (see the tenant-table rules in
[database.md](database.md)).

## Turn it on

1. Apply the migration before or with the first release that has the table.
2. Upgrade every deletion executor that can run, including any drain job
   pinned to its own image, to a release that lists `agent_group_bindings`.
   Or suspend the executors and wait until no run is in flight.
3. Upgrade every serving relay to a release that has the table. Leave
   `BUZZ_AGENT_BINDINGS` unset during the rollout, so a mixed fleet writes no
   binding.
4. Set `BUZZ_AGENT_BINDINGS=true` on every relay.
5. Check it: bind one key, confirm that a personal claim of that key is
   refused, then delete a test community that has a binding and confirm the
   row is gone.

## Turn it off or roll back

- **Stop new bindings:** unset `BUZZ_AGENT_BINDINGS`. Existing bindings stay
  in force, because the writers above still read them.
- **Roll back a release while no binding exists:** safe. Keep the table.
- **Roll back a release once any binding exists:** the rollback target must
  be a release that has the table. An older release ignores the bindings, as
  above. To check whether any binding exists:

  ```sql
  SELECT community_id, count(*) FROM agent_group_bindings GROUP BY 1;
  ```

- **Never drop the table** while a deletion executor that can run lists it.

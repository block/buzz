# Agent group binding deployment

A group can own an agent key ([NIP-OA, Group Ownership](nips/NIP-OA.md#group-ownership)).
The relay stores each binding in `agent_group_bindings` (migration
`20261209180420_agent_group_bindings.sql`), and serves new bindings at
`POST /agent-bindings` only when `BUZZ_AGENT_BINDINGS=true`. The default is
off, and while it is off the route answers 404.

This release does not make relay admission check bindings. Admission is NIP-42
auth, NIP-FI tokens and relay invite claims, including an ordinary invite with
no owner, which still admits a bound key. Do not turn bindings on in
production until a release whose admission paths all enforce the binding
serves everywhere.

Keep the flag off for rollout until `POST /agent-bindings` also lets a shared
agent bind only to a group its operator provisioned. Today it accepts any live
group in which the caller is an owner, admin or member, and any community
member can create a group. Restricting group creation alone is not enough,
because groups that already exist would still be eligible.

## Why the order matters

The binding is enforced by every writer that reads the table:

- The personal owner writer refuses a bound key (`user.rs`, shared by direct
  links and invite claims).
- The group roster writer refuses a bound key in any role
  (`put_members_on` in `channel_members.rs`).
- A group archive, restore or delete moves the group's bindings.

A relay release from before this table ignores it. If that release serves
while a binding exists, it can give the bound key a personal owner, or put it
in a group. A deletion executor from before the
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
4. In production, also deploy binding-aware admission on every relay, and a
   bind route that accepts only groups provisioned for shared agents (see
   above). Until both ship, turn bindings on only in a test deployment.
5. Set `BUZZ_AGENT_BINDINGS=true` on every relay.
6. Check it: bind one key, confirm that a personal claim of that key is
   refused and, in production, that an ordinary invite claim by it is
   refused, then delete a test community that has a binding and confirm the
   row is gone.

## Turn it off or roll back

- **Stop new bindings:** unset `BUZZ_AGENT_BINDINGS`. Existing bindings stay
  in force, because the writers above still read them.
- **Roll back a release while no binding exists:** safe. Keep the table.
- **Roll back a release once any binding exists:** the rollback target must
  enforce the existing bindings: it must have the table, the writers above
  and, in production, binding-aware admission. An older release ignores the
  bindings, as above. To check whether any binding exists:

  ```sql
  SELECT community_id, count(*) FROM agent_group_bindings GROUP BY 1;
  ```

- **Never drop the table** while a deletion executor that can run lists it.

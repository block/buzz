# Rolling back stored Git grants

Stored grants (kind:9062, the `git_grants` table) replaced the NIP-OA `git=`
tag grant. This is how to return to the tag grant on a database that has
already applied migrations 20261209170202 and 20261209170203.

## Rolling out

A deletion executor from a release before stored grants doesn't purge
`git_grants`. It can complete a community deletion and leave that
community's grants behind. So follow the rollout order in
[database.md](database.md#checklist-adding-a-tenant-owned-community_id-table):

1. Apply migrations 20261209170202 and 20261209170203.
2. Upgrade every deletion executor that can run, including a drain job
   pinned to its own image, or suspend them and wait until no run is in
   flight.
3. Then deploy the relays that accept grants (kind:9062).
4. Check it on a disposable community made for the test: issue one grant
   there, delete that community with an upgraded executor, and confirm its
   `git_grants` rows are gone.

The rollback below keeps `git_grants` in the deletion catalogs, so every
executor after it still purges the table.

## What stays

A plain `git revert` of the grant commits removes three things that a
database which ran them still needs:

- `migrations/20261209170202_git_grants.sql` and
  `migrations/20261209170203_git_grants_revoke_event.sql`. With
  auto-migration on, a relay without them refuses to start: `migration
  20261209170202 was previously applied but is missing in the resolved
  migrations`. The grant commits added these files as 0114 and 0115, and
  merges of `main` moved them after `main`'s later migrations, then to UTC
  timestamp names. Reverting the commits that added them deletes the moved
  files or stops on a conflict, so keep all of `migrations/` as it is.
- The `git_grant_changed` audit action in `crates/buzz-audit/src/action.rs`.
  Without it, `buzz-admin audit-verify` fails with `unknown audit action in
  database` for any community that ever issued or revoked a grant. Keep the
  whole `crates/buzz-audit` crate: the range below also lists a fix there
  that governance needs.
- `git_grants` in the deletion catalogs (`EXPECTED_SCOPED_TABLES` and
  `PURGE_SCOPED_TABLES` in `crates/buzz-db/src/store/deletion.rs`). Without
  it, community deletion leaves the table's rows.

Keep them, and the schema files that describe the table and its indexes. The table stays
in place and nothing reads it.

## Steps

The grant commits are the 15 commits on block/buzz#9873 from `f47c34b49`
(exclusive) to `2d8893be8` (inclusive), skipping merges of `main`. Both
ends are pinned: later commits on the PR, such as the land's deadline and
read-order fixes, are not grant commits and must stay. A squash merge does
not put them on `main`, so revert each one's patch rather than the squash
commit, which also carries the rest of #9873. They remain reachable from
`refs/pull/9873/head`, and `git rev-list` lists them newest first, the order
to revert them in. The block stops at the first failed step, so a failed
check reverts nothing.

```sh
base=$(git rev-parse HEAD) &&
git fetch origin refs/pull/9873/head &&
git merge-base --is-ancestor 2d8893be8 FETCH_HEAD &&
test "$(git rev-list --first-parent --no-merges --count f47c34b49..2d8893be8)" = 15 &&
git revert --no-commit \
  $(git rev-list --first-parent --no-merges f47c34b49..2d8893be8)
```

If a later change on `main` touched the same lines, `git revert` stops
with a conflict. Keep `main`'s side, remove only what the grant commits
added, `git add` the file and run `git revert --continue` until it
finishes. Then put back what stays and make one commit:

```sh
git reset --soft "$base"
git restore --source="$base" --staged --worktree -- \
  migrations schema \
  crates/buzz-audit \
  crates/buzz-db/src/store/deletion.rs \
  crates/buzz-db/src/runtime/migration.rs
git commit --signoff -m "Roll back stored Git grants"
```

`migration.rs` is kept for its migration assertions. Everything else returns to
the tag grant. Agents must then carry a NIP-OA `git=` grant again, since
stored grants no longer count.

## Check it

On a copy of a database that has applied 20261209170202 and 20261209170203 and holds grants:

1. `buzz-admin migrate` completes.
2. `buzz-admin audit-verify` reports `"verified": true`.
3. A relay with `BUZZ_AUTO_MIGRATE=true` starts, and a push credited by a
   NIP-OA `git=` grant lands.

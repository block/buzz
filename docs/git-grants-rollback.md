# Rolling back stored Git grants

Stored grants (kind:9062, the `git_grants` table) replaced the NIP-OA `git=`
tag grant. This is how to return to the tag grant on a database that has
already applied migration 0114.

## What stays

A plain `git revert` of the grant commits removes three things that a
database which ran 0114 still needs:

- `migrations/0114_git_grants.sql`. With auto-migration on, a relay without
  it refuses to start: `migration 114 was previously applied but is missing
  in the resolved migrations`.
- The `git_grant_changed` audit action in `crates/buzz-audit/src/action.rs`.
  Without it, `buzz-admin audit-verify` fails with `unknown audit action in
  database` for any community that ever issued or revoked a grant. Keep the
  whole `crates/buzz-audit` crate: the range below also lists a fix there
  that governance needs.
- `git_grants` in the deletion catalogs (`EXPECTED_SCOPED_TABLES` and
  `PURGE_SCOPED_TABLES` in `crates/buzz-db/src/store/deletion.rs`). Without
  it, community deletion leaves the table's rows.

Keep them, and the schema files that describe the table. The table stays
in place and nothing reads it.

## Steps

The grant commits are every commit on block/buzz#9873 after `f47c34b49`
except the merges of `main`. A squash merge does not put them on `main`, so
revert each one's patch rather than the squash commit, which also carries
the rest of #9873. They remain reachable from `refs/pull/9873/head`, and
`git rev-list` lists them newest first, the order to revert them in.

```sh
base=$(git rev-parse HEAD)
git fetch origin refs/pull/9873/head
git revert --no-commit \
  $(git rev-list --first-parent --no-merges f47c34b49..FETCH_HEAD)
```

If a later change on `main` touched the same lines, `git revert` stops
with a conflict. Keep `main`'s side, remove only what the grant commits
added, `git add` the file and run `git revert --continue` until it
finishes. Then put back what stays and make one commit:

```sh
git reset --soft "$base"
git restore --source="$base" --staged --worktree -- \
  migrations/0114_git_grants.sql \
  schema/schema.sql schema/tables/public/git_grants.sql \
  crates/buzz-audit \
  crates/buzz-db/src/store/deletion.rs \
  crates/buzz-db/src/runtime/migration.rs
git commit --signoff -m "Roll back stored Git grants"
```

`migration.rs` is kept for its 0114 assertions. Everything else returns to
the tag grant. Agents must then carry a NIP-OA `git=` grant again, since
stored grants no longer count.

## Check it

On a copy of a database that has applied 0114 and holds grants:

1. `buzz-admin migrate` completes.
2. `buzz-admin audit-verify` reports `"verified": true`.
3. A relay with `BUZZ_AUTO_MIGRATE=true` starts, and a push credited by a
   NIP-OA `git=` grant lands.

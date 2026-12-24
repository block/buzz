# DM conversion deployment

A kind:9002 with `["channel_type", "stream"]` makes a group DM a private
channel in place (see [NOSTR.md](../NOSTR.md)). The first relay running
[#10539](https://github.com/block/buzz/pull/10539) accepts conversions and
advertises `buzz-dm-convert` immediately. There is no switch.

## Before the conversion release

For a rolling upgrade, first deploy a build **without #10539** that contains
both changes on every serving relay.

- [#10584](https://github.com/block/buzz/pull/10584) makes activity readers
  check `personal_read_accounts.reset_seq` on every `since` read.
- [#10637](https://github.com/block/buzz/pull/10637) makes writers check
  DM-only agent removal permission under the same membership lock that
  conversion takes.

For each serving instance, read `build.source_sha` from `/_status` on its
[health listener](deployment-identity.md#runtime-inspection). A public
endpoint identifies only the instance that answered. In an up-to-date
checkout with the GitHub CLI installed, set `source_sha` to that instance's
full commit SHA. Run this check for each instance.

```sh
writer_sha=$(gh pr view 10637 --repo block/buzz --json state,mergeCommit \
  --jq 'select(.state == "MERGED") | .mergeCommit.oid') &&
test "${#writer_sha}" -eq 40 && test "${#source_sha}" -eq 40 &&
git merge-base --is-ancestor bd8eacf3e3a3d8f916ff3917c891455adca07eca "$source_sha" &&
git merge-base --is-ancestor "$writer_sha" "$source_sha"
```

Proceed only if the check exits with status 0 on every instance. An unmerged
writer fix, an unknown build or an instance that still runs an older version
blocks the rollout. Drain outstanding requests and stop any remaining older
instances before starting conversion. Keep both prerequisites on rollback.

## Upgrading directly

If you cannot deploy the prerequisite build first, drain and stop **all**
old instances before starting **any** instance with conversion. This requires
downtime. A rolling update straight to conversion leaves unsafe overlap.

## Why both changes are needed

An older reader can advance a member's activity marker past a conversion
without resetting the list. Their client may keep the DM until a full refresh.

An older writer can authorize removal of another person's agent while the
conversation is still a DM, wait for conversion, then remove the agent from
the private channel. Conversion ends an ordinary member's permission to do that.
The reader update alone cannot prevent this removal.

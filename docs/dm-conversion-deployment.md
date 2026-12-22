# DM conversion deployment

A kind:9002 with `["channel_type", "stream"]` makes a group DM a private
channel (see `NOSTR.md`). It must make each member's activity list load again,
because `GET /buzz/v1/me/activity?since=` cannot say that a row changed kind.

It ships in two releases:

1. **Reader release: the first relay release that contains
   [#10584](https://github.com/block/buzz/pull/10584).** It adds
   `personal_read_accounts.reset_seq`, and every `since` read checks it.
   Nothing sets it yet.
2. **Conversion release: the first that contains
   [#10539](https://github.com/block/buzz/pull/10539).** It accepts
   conversions, advertises `buzz-dm-convert`, and sets `reset_seq` in the
   conversion's transaction.

The reader release is a required stop. There is no switch: a relay accepts and
advertises conversions as soon as it runs the conversion release.

## Before the conversion release

Deploy the reader release. For each serving pod, read `build.source_sha` from
`/_status` on its [health listener](deployment-identity.md#runtime-inspection).
In an up-to-date checkout, set the shell variable `source_sha` to that pod's
40-character commit SHA and run this check for #10584.

```sh
git merge-base --is-ancestor bd8eacf3e3a3d8f916ff3917c891455adca07eca "$source_sha"
```

Proceed only if the command exits with status 0 for every serving pod.
The public NIP-11 response describes only the pod that answered.

## Upgrading from an older version

An upgrade straight to the conversion release, from a version without #10584,
skips the reader release. Do one of these instead:

- Deploy a version that contains #10584 but not #10539 first, and finish the
  check above before the conversion release.
- Stop every old relay before starting any relay on the conversion release, so
  the two never serve at the same time. A rolling update does not do this.

## If the stop is skipped

While both versions serve, an older pod can answer a `since` read without the
reset and move that person's marker past the conversion. Their client may then
list the DM beside, or instead of, the channel until it loads the list again
from the start. No message or permission is wrong, and once every pod runs the
conversion release it cannot happen to a later conversion.

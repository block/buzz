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

Deploy the reader release and wait until no older relay pod serves. Check every
pod, not one answer from the public address: `/_status` on the health listener
gives `build.source_sha` (see [deployment-identity.md](deployment-identity.md)),
and that commit must contain #10584:

```sh
git merge-base --is-ancestor <#10584 merge commit> <source_sha>
```

NIP-11 also has `source_sha`, but it describes only the pod that answered.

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

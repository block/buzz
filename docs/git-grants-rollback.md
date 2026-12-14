# Git governance rollback compatibility

This rollback removes the Git governance runtime introduced by #9873, but keeps
its database expansion. It is not the earlier grant-only rollback procedure:
that procedure reverted intermediate commits on the feature branch and restored
NIP-OA `git=` grants. The parent of the squash merge did not implement those
grants, and this rollback does not add them.

## What stays

- All five migrations `20261209170200` through `20261209170204`, byte-for-byte,
  with their desired-state schema. SQLx auto-migration must still recognize
  versions and checksums already recorded in a migrated database.
- All six governance/Git audit actions and the general `buzz-admin audit-verify`
  verifier. Existing governance and grant rows must remain readable and their
  audit chain verifiable.
- `git_grants` in the community deletion inventory and purge catalogs, with
  its fencing/purge regression and migration/schema-drift assertions. Every
  deletion executor must retain this compatibility while the table exists.
- Historical governance event kind registrations and user-deletion dispositions.
  New governance commands/evidence/grants (9060–9062) are refused, not stored as
  ordinary content. Existing records are not rewritten or deleted.

No new migration, data repair, trigger, function, or foreign key is introduced.
The retained grant and repository-authority columns become unused runtime data;
they are not dropped, backfilled, or interpreted as legacy authorization.

## Restored behavior and limits

Git reads require current readable membership in the channel named by the
announcement. Push policy restores repository-key/recorded-owner authority and
channel-role checks with the announcement's legacy protections. The write-only
`writer` role is denied on the restored read and push paths, including the
repository-owner push shortcut. Unknown protection tokens again have the
legacy warning-and-skip behavior. Stored grants, floors, rules, evidence,
secret scanning, atomic lands, and governance read/refusal/land receipts are
not enforced by this runtime. Newer clients' `buzz gov` and `buzz repos grant`
commands are refused. Announcement keys and recorded owners regain their legacy
push authority; an announcement no longer needs to earn push through the new
channel-only governance rules. The dedicated `search_primary` pool and its metric
series disappear. An existing `BUZZ_DB_PRIMARY_SEARCH_POOL_SIZE` setting is
retired and produces a startup warning rather than configuring a pool.

**Private NIP-34 metadata filtering is also rolled back.** Git smart-HTTP reads
still have their channel gate, but NIP-34 announcements, issues, patches, pull
requests, statuses and ref-state events no longer inherit a private repository's
channel visibility on history, search, COUNT or live delivery. Do not treat a
private Git channel as a metadata privacy boundary on this rollback.

This change intentionally steps back from the target in `VISION_GOVERNANCE.md`;
it is a rollback option, not completion of that design.

## Before deploying

A Draft PR and automated checks do not authorize deployment. Keep Git writes
closed and drain every governance/legacy writer and in-flight operation before
changing runtime versions. If governance has served writes, reconcile its
Postgres authoritative manifests against object-store pointers before restoring
the legacy object-store commit path; this code does not do that reconciliation.
There is no supported reconciliation command in this rollback. Deployment must
wait for an inventory of environments that ran #9873 with live Git writes and a
per-database comparison of every non-null `git_repo_names.manifest` against the
repository's object-store pointer. An operator must resolve any mismatch through
a separately reviewed procedure before writes resume; this document does not
authorize accepting lost pushes.

Likewise review stored bindings, rules, grants and identity-expiry expectations:
this runtime will not enforce them as governance did. Do not reopen traffic on
an unreconciled or privacy-incompatible deployment.

## Before rolling forward again

While rollback relays serve writes, `git_repo_names.manifest` and the stored
`channel_id` authority pin stop tracking the legacy path. Re-enabling governance
is not just deploying the newer binary:

- For an **ungoverned** repository only, governance can adopt a legacy push
  chain built on the stored manifest within 32 parents. A fork or a chain
  beyond that bound refuses further pushes and default-branch changes with
  HTTP 409.
- For an **already governed** repository, even one legacy push outside the
  stored manifest cannot be adopted: further pushes and default-branch changes
  return HTTP 409. This includes a repository with an accepted rules, labels
  or binding document, or one in a community with an accepted floor. The
  32-parent allowance does not apply. Reads continue serving the stored
  committed manifest, not the legacy pointer's newer state.
- Re-announcing a repository under a different channel does not update the old
  authority pin. Governance gives that stored pin precedence over the
  announcement, so a later rollout can snap access back to the old channel,
  restoring its members' access and excluding the new channel's members.

Keep writers drained during a future transition. Inventory manifests, pointer
chains and announcement/pinned-channel bindings, then use a separately reviewed
reconciliation procedure and verify the resulting access before re-enabling
reads or writes. Neither this rollback nor its tests provide that tool or
approve a roll-forward with stale authority.

## Isolated acceptance checks

On an isolated copy of the intended database:

1. Run `buzz-admin migrate` twice; all retained versions/checksums must match.
2. Run `buzz-admin audit-verify` for communities with historical governance and
   grant actions; require `"verified": true`.
3. Start the rollback relay with `BUZZ_AUTO_MIGRATE=true` and confirm readiness.
4. Exercise clone/fetch/push/default-branch management as a permitted member;
   downgrade to `writer` and verify refusal. Stored grants must not add access.
5. Delete a disposable community containing grants with the rollback deletion
   executor and verify its `git_grants` rows are purged.

Require independent review and human acceptance of these behavior changes
before marking the PR ready or deploying it.

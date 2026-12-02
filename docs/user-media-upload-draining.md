# Inspect active upload tickets

```sh
buzz-admin user-deletions wait-for-draining --pubkey <hex-or-npub>
```

The command reads the primary database once and prints ticket counts by
community. Exit 0 means the query found no blocking tickets at that moment.
Active tickets from the user or their agents, and tickets with an unknown
uploader, produce a nonzero exit. The report lists up to 1,000 communities
and sets `truncated` when more matched. The command can run at any time and
does not change access or advance a deletion request.

See the [executor guide](operator-user-deletion-executor.md#uploads-between-the-gate-and-media-cleanup)
for the rollout order, ownership rule, and workflow behavior.

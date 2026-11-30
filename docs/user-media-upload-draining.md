# Check ongoing uploads for a gated user

After the caller has disconnected the user and blocked new uploads for the user
and their agents, check the current upload tickets on the primary database:

```sh
buzz-admin user-deletions wait-for-draining --pubkey <hex-or-npub> --uploads-blocked
```

The command reads once and reports counts by community. A current ticket for the
user or their agent returns a nonzero exit. Rerun to see current activity.
Expired and released tickets are excluded. The result describes the tickets at
the time of the query. The deletion worker checks these tickets after the placeholder gate and before
media cleanup. Active or unattributed tickets keep the current stage running with
a saved waiting observation. The worker exits with code 3. Rerun the same request
to check again. Once tickets clear, the workflow advances to `purge_media`.
The placeholder gate itself does not block uploads.

Apply migration 0110 before upgrading upload servers. Older servers can create
tickets without an uploader. The report counts these separately as unattributed
and returns nonzero while any such ticket is active.
The new relay checks for both attribution columns before reporting readiness.
Upgrade every upload server and allow older tickets to finish or expire before
starting deletions. If the report spans more than 1,000 communities, it lists
the first 1,000 and sets `truncated` to true. The workflow still waits.

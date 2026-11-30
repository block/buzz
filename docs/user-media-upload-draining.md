# Check ongoing uploads for a gated user

After the caller has disconnected the user and blocked new uploads for the user
and their agents, check the current upload tickets on the primary database:

```sh
buzz-admin user-deletions wait-for-draining --pubkey <hex-or-npub> --uploads-blocked
```

The command reads once and reports counts by community. A current ticket for the
user or their agent returns a nonzero exit. Rerun to see current activity.
Expired and released tickets are excluded. The result describes the tickets at
the time of the query. Gating and workflow transitions belong to the caller.

Apply migration 0109 before upgrading upload servers. Older servers can create
tickets without an uploader. The report counts these separately as unattributed
and returns nonzero while any such ticket is active.

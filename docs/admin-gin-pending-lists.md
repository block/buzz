# Inspect or flush GIN pending lists

GIN indexes normally buffer inserts in a pending list (`fastupdate=on`). Reads
must also inspect that buffer; many containment alternatives can make this
expensive. PostgreSQL merges pending entries into the main index during normal
maintenance. An operator can explicitly request that merge without changing
index settings:

```bash
buzz-admin clean-gin-pending-lists --dry-run
buzz-admin clean-gin-pending-lists --partition events_p2026_01
buzz-admin clean-gin-pending-lists --statement-timeout-secs 60
```

Use the writer `DATABASE_URL` with the index owner's PostgreSQL credentials (or
equivalent privileges), as with other writer admin commands. This command does
not acquire or elevate credentials. It does not need a relay connection or
Redis. It is deployment-wide physical index maintenance, not a community data
repair; it neither changes event rows nor changes membership or visibility.

- `--index` defaults to `idx_events_tags_gin`. Names are unqualified, resolved in
  the connection's current schema (normally `public`). Partitioned indexes expand
  recursively to physical leaf indexes; standalone GIN indexes also work.
- `--partition` matches a leaf table name or leaf index name. An unknown name is
  an error, not a successful no-op. Leaves outside the current schema or indexes
  that are not valid/ready/live are refused before cleanup starts.
- `--dry-run` lists leaf names and main-fork sizes without flushing anything.
- `--statement-timeout-secs` is 1–600 (default 60), applied locally to each
  statement in each leaf's own transaction, including lock acquisition. There
  is no single transaction holding locks across the whole index tree.

Output is pretty-printed JSON with `schema_version: 1` and a `report` containing
`dry_run`, `indexes_matched`, `indexes_cleaned`, `total_pages_cleaned`, and
per-index `schema_name`, `index_name`, `table_name`, `size_before_bytes`,
`pages_cleaned`, `duration_ms`, and `error`.

**Units matter:** `gin_clean_pending_list` returns pending **pages**, not bytes.
The report preserves that native unit. The size field is an actual index size
in bytes, not a count of space reclaimed. Merging entries does not promise to
shrink the index file, and pending pages can refill immediately under writes.
An immediate rerun on an idle index normally reports zero pages cleaned.

Failures (including concurrent drops, ownership failures and timeouts) are
retained per leaf; successful earlier leaves are not hidden or retried. Any
per-leaf failure produces a nonzero exit status. Inspect the JSON before
retrying: a failed run may have partially completed, and physical index
maintenance is not an all-or-nothing data transaction. Invalid selections fail
before any cleanup. A dry run is not an authorization or future-success proof.

This is an explicit operator command, not startup behavior or a migration. It
does not change `fastupdate`, pending-list limits, vacuum policy or other tuning.
To inspect, tune, or reset `gin_pending_list_limit` and `fastupdate` online, see
[docs/admin-gin-tuning.md](admin-gin-tuning.md). Review load and latency before
running a broad cleanup on a busy writer.

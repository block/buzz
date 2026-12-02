# Activity storage for /buzz/v1

`BUZZ_V1_ENABLED=true` opts into `/buzz/v1`; it is disabled by default.
Conversation history, live events, edits and deletion remain Nostr-authoritative.
These tables hold the per-person activity list: conversations, threads and
mentions with their unread state. This version stores and repairs them and
reads them through `Db::activity`; no HTTP route serves them yet, and
`GET /buzz/v1/me/sidebar` keeps working as documented in
[buzz-v1-read-state.md](buzz-v1-read-state.md). Legacy NIP-RS continues
unchanged and is never read by the relay.

## Stored state

| Table | One row per | Holds |
|---|---|---|
| `channel_heads` | conversation | newest top-level message with its arrival, text and latest edit |
| `thread_heads` | thread with a reply | newest reply with its arrival and text |
| `personal_read_frontiers` | person and scope | read position, state, manual unread, when the person was last part of the thread, their change counter at their last write |
| `personal_read_accounts` | person | when unread tracking started, their change counter |
| `event_mentions` | person tagged in an event | now also the event's arrival and thread root |

The event log is the truth. The two shared tables are caches of it that prove
their own freshness: each row records the newest stored event it accounts for
(`seen_at`), and a read asks the log, with index probes per row, whether
anything newer exists, or whether a message signed in the 15 minutes before
`seen_at` arrived after the cached one. A row that is missing, behind, or names a deleted
message is rebuilt from history before it is returned. So a lost write is
found by the next read (the exceptions are under Limits), and history from
before these tables is filled once by an operator (Rollout, below) so that
first reads do not have to. The 15-minute window bounds that check; it is not
a proof that every row is fresh, so the shared rows are not guaranteed to be
rebuildable from the log in every case (Limits).

- **On a message.** The storing transaction only records in memory what it
  stored. After it commits, a background writer in the same process coalesces
  per channel and writes the shared rows about 25 ms later, in its own
  transactions of 64 channels each. A busy channel costs one write per interval per relay process,
  and no message transaction holds or waits for a shared row. The same write
  moves the author's read position and marks the thread as one the parent's
  author and the people tagged are part of. Only a relay with
  `BUZZ_V1_ENABLED` on does this. A relay with it off, and any other process
  that stores messages (`buzz-admin`, for one), does none of it, so the API
  costs nothing until it is turned on.
- **On shutdown.** Once a relay has stopped serving it waits up to three
  seconds for the writes still in memory, so a deploy or a restart normally
  loses none. The wait is best effort: channels still unwritten when it runs
  out are counted (below) and left to the next read's rebuild, as are the
  writes of a process that is killed or crashes.
- **On a read.** A first page and a `since` read check the person's joined
  channels and live threads and rebuild what is behind. A read rebuilds for at
  most 2.5 seconds, 64 rows per transaction, and four reads rebuild at once
  per process. Rows it did not reach, and the rows of a read that could not
  get a turn, are served as stored, and the next read continues. A
  conversation not yet rebuilt is still listed, with no preview and placed by
  its creation time; it is not shown as unread for messages older than the
  account's start, which is all a rebuild could add.

The marker is `{counter, database time}`. A `since` read returns the person's
rows with a higher counter, plus shared rows and memberships changed
after the marker's time less 30 seconds.

Three counters say how often the accepted losses below happen. They should
stay at zero in normal running:

| Counter | Counts |
|---|---|
| `buzz_db_activity_write_failures_total` | shared-row writes given up on: a bound was hit or eight attempts failed. The next read rebuilds the row, except for a thread beyond the per-channel bound of one write interval (256 threads), which is rebuilt only when the row is next rebuilt for another reason. An edit beyond its bound (32) marks the channel's row unverified, so the next read rebuilds it. |
| `buzz_db_activity_people_writes_dropped_total` | writes of people's own rows given up on. Nothing rebuilds these (first limit below). |
| `buzz_db_activity_unwritten_at_shutdown_total` | channels still unwritten when the shutdown wait ran out. |

`buzz_db_activity_repairs_skipped_total` and
`buzz_db_activity_repairs_unfinished_total` count reads that could not get a
turn to rebuild, or ran out of time; both are expected while a deployment's
rows are first being built.

### Limits

These are accepted. Each is rare, and the counters above watch the first two.

- **A lost write of a person's own row is not repaired.** People's own rows
  are written separately from the shared rows and before them, and nothing
  rebuilds them. If that write is lost (the process was killed before it ran,
  or eight attempts failed), the author may see their own message as unread,
  and a person replied to or tagged in it is not added to its thread: the
  thread is missing from their list until its next reply. The mention row is
  unaffected. These writes have no durable record; making them durable, or
  rebuildable from the log, is follow-up work.
- **A lost write of a shared row is repaired by the next read, with a
  hole.** After eight failed attempts the rows are marked unverified and
  changed, so the next read of any kind rebuilds them. After a killed process
  the next read still finds the gap, even for a message signed in the same
  second as, or up to 15 minutes before, the newest event the row accounts
  for. It misses it when another event in that channel, signed more than 15
  minutes after it, was written first (a reaction, a reply inside a thread, a
  message for agents only). Then the row is stale until the channel's next
  top-level message, and right again from it on.
- **Moderation notices can arrive late.** The relay signs a moderation notice
  with the time its outbox row was created, so that racing workers build the
  same event. A notice retried, or held up by an outage, can be stored more
  than 15 minutes after its signed time, which no other message can. The
  repair above misses such a notice only if its hand-off was lost too.
- A message with an author time ahead of the relay's clock is checked for only
  once that time has passed.
- Threads you neither muted nor flagged leave the list 30 days after
  you were last part of them.
- Mention rows written before this migration have no arrival time and are not
  listed or counted until the backfill below fills them, for the last 30 days.
- The unread mention total, and each page of the mention feed, examines at
  most 2,000 of the person's mentions.
- A read looks for a missing thread row in every thread on the person's
  list, but checks only the 512 most recently engaged threads for a stale
  one. For a person on more than 512 threads, an older thread whose row is
  stale (its write was lost, the row exists) stays stale until its next
  write, or a read that names it. A thread on the list only because it is
  muted or flagged unread has no engagement time and is checked last. This is
  the same loss as the lost-write limits above.
- The rebuild examines a conversation's newest 512 events and a thread's newest
  512 replies. A conversation whose newest 512 events hold no top-level message
  (a channel where everything since is reactions, edits or thread replies)
  shows no preview until a new one arrives.
- A `since` read walks all of the person's thread rows, live or not. They
  grow with every thread a person has ever been part of.
- At most 64 people tagged by one message, and 1,024 people per channel per
  write interval, are marked part of a thread.
- A thread stops being unread 30 days after you were last part of
  it, without a `since` change.

Apply migrations 0114 and 0115 (or the equivalent desired schema). 0114 creates
`channel_heads` and `thread_heads` empty, adds nullable or defaulted columns to
the three existing tables and makes `personal_read_frontiers.through_timestamp`
nullable. The two shared tables have no index beyond their primary key: every
read reaches them by key from the person's own rows. 0115 builds the one new index, on
`event_mentions` by person and arrival, inline and verifies it.
0115's inline build is bounded; on a large `event_mentions` build the index
first (Rollout, step 0). The previous release never reads or writes the new columns, and its
inserts keep working against the migrated schema.

### Rollout

Relays write these rows only while `BUZZ_V1_ENABLED=true`. History stored
before that is filled once, by an operator, after every relay runs with it on:
both when the release arrives with the API on, and when the API is turned on
later, for the messages stored while it was off. Best before clients read the
list, though not required: a client that already holds a marker gets the
threads the backfill adds from its next `since` read, and the mentions when it
next reads the feed.

0. **Large deployments, before the migrations.** `event_mentions` is large.
   Apply 0114, build the index with `CREATE INDEX CONCURRENTLY` (the
   statement is in 0115's header), then apply 0115, which verifies it and
   skips an index that already exists.
1. `psql -X -v ON_ERROR_STOP=1 -f scripts/maintenance/backfill-activity.sql`.
   For messages of the last 30 days it fills the arrival time and thread root
   of mention rows, and makes people part of the threads they replied in, were
   replied to in or were tagged in. It works in windows of at most one hour
   and 5,000 messages that each commit, respects community deletion, never
   moves a read position or an engagement time backward, and ends with a
   validation query that returns `0|0`. Stop and rerun it freely until
   clients use the API, and never after: a rerun would undo a person's move
   of their read position back in a thread they replied in.
2. `buzz-admin warm-activity`, once per community. It builds every
   conversation's row and the row of every thread with a reply in the last 30
   days, in the batches a read uses, and rebuilds only rows that are missing or
   behind. It is safe while the relay serves and safe to run again. A batch
   that keeps failing is skipped and reported, with a non-zero exit; run it
   again, or leave those rows to the first read.

Skipping either is safe: mentions and threads from before the API was on stay
off the lists, and first reads rebuild the shared rows themselves, 2.5 seconds at a
time.

## Privacy and lifecycle

These typed relational rows are signer-private application state, **not
self-encrypted**. Database operators can see reading progress; ordinary Nostr
queries, search and moderator interfaces do not expose it. No public receipts
are emitted. Storage grows by touched contexts, not observed messages, and has
no fixed context-count ceiling.

Leaving/rejoining does not erase progress; revoked access hides it. Soft-deleted
channels are inaccessible. None of these tables has a foreign key (migration
0102 dropped the frontiers' two), so a hard-deleted channel's rows, or a
deleted account's frontiers, stay until community erasure and are never read,
because every read starts from current membership. Account deletion clears the
previews `channel_heads` and `thread_heads` keep of the messages it erases or
scrubs. Community erasure
inventories these tables, `channel_heads` and `thread_heads` included. They
are written only through the relay's community-admitted transactions and carry
no write-fence trigger. There
is no new public account export/reset endpoint. Operator-assisted erasure/export
must use the established authenticated operational process and explicitly scope
both community and actor; never equate the read-time horizon with data erasure.

There is no down migration, and disabling the API is not a rollback. A relay
built before 0114 that restarts with `BUZZ_AUTO_MIGRATE=true` (the Helm default)
refuses to start on the migrated schema. Whole-community deletion run from a
build older than #9815 rejects the two new tables. A deletion approved on the
earlier schema and not yet fenced fails structural revalidation after 0114:
take pending approvals back through operator review before rollout, and do not
rewrite them.

Roll out disabled-by-default to controlled accounts after agent and human live
acceptance. Deploy this build to every relay before turning the API on. While
older relays still run, a read mark one of them handles can leave a read
position without its message id on a row this build's writer created; the
person's next mark fills it in. Disabling the API unmounts it and leaves the tables in place. It
also stops the background writer (On a message, above), so the shared rows
and people's own rows fall behind while it is off; mention rows are still
written. A read repairs a missed message only within the 15-minute window
above, so before re-enabling after more than 15 minutes run
`buzz-admin warm-activity` for each community to bring the shared rows up to
date. Nothing rebuilds people's own rows for messages sent while it was off:
authors may see those messages as unread, and threads they pulled people into
are missing from those people's lists until their next reply (Limits). v1
clients lose access to read state and keep their unsent intents until it
returns. Neither setting changes NIP-RS state or how NIP-RS requests are
processed. While enabled, v1 requests count against the signer's existing
API-call quota and share the existing writer database pool with other relay
work.

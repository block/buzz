# Buzz push notes

Push is experimental. These notes capture current decisions; we will write a
stable specification after validating the design through launch and use.
[NIP-PL](nips/NIP-PL.md) is background, not the current Buzz contract.

- Relays advertise `buzz-push-v1`, never `nip-pl`. Updated clients require it.
- Compatible changes keep the capability name. Incompatible behavior that
  clients must distinguish gets a new version.
- A relay lists `buzz-push-lease-v2` only while
  `BUZZ_PUSH_LEASE_V2_ADVERTISED=true` (off by default). It means every
  node behind the origin accepts v2 leases. Clients that need signed preview
  lookups must also check for `buzz-v1-push-eligible` before opting in.
  Keep advertisement off during mixed-version deployment. Clients send
  v2 leases with optional `skip_aware` only where the relay advertises
  lease v2. The relay uses an extension name because shipped mobile builds
  reject a push descriptor with a member they don't know.
- Retry a v2 publication or renewal once as v1 only for
  `invalid: unsupported version` or `invalid: unknown field: skip_aware`.
  Clear the cached v2 capability for that origin and use v1 until a fresh
  NIP-11 document lists `buzz-push-lease-v2` again. Other rejections,
  including stale generations and quota failures, do not trigger fallback.
- Each gateway serves one server-configured Apple application and APNs transport.
  Enrollment, transcripts, grants, leases and discovery have no application-profile
  selector. The relay advertises transport classes in `class_support`.
- Existing grants and pending enrollment records are not migrated. The new client
  uses separate Keychain records and enrolls again. Keep old production push
  disabled so released clients never acquire legacy push authority.
- Stop old gateway replicas before cutover. The gateway migration requires an
  empty authority store because endpoint fingerprints changed. The relay migration
  requires no active legacy leases. Neither migration deletes that state.
- Publish the matching gateway image and chart, update deployment configuration,
  then enable the new relay capability. Verify enrollment, delivery, renewal and
  revocation on a physical device before production activation.

## Channel identifier grammar

Relays advertise `h_grammar: "uuid-v4-lowercase"`. Mobile also accepts
`uuid-lowercase`, which drops the UUID version and variant restriction so
UUIDv5 starter channels can be subscribed. Against a `uuid-v4-lowercase` relay,
mobile checks positive and ignore channel filters before enrollment or
publication. It keeps the desired filters and rechecks relay capabilities every
five minutes rather than sending a lease the relay would reject.

Do not change the relay advertisement until mobile builds that only parse
`uuid-v4-lowercase` have drained. Those builds parse the descriptor before
renewal, opt-out and revocation, so a new grammar would leave their existing
leases active until expiry.

## Workflow owner attribution

The relay signs workflow messages. Their first `p` tag,
`["p", <owner>, "", "owner"]`, names the workflow owner so clients can show
who owns the message. On an event marked `["buzz:workflow", "true"]` that tag
is attribution, not a mention: `#p` filters (live, history through the mention
index, and push leases), operator listeners and the push hellthread gate all
skip it, so the owner is not notified by every run of their workflow. When a
workflow mentions its owner, the relay adds a plain `["p", <owner>]`, which
notifies them like any mention. Mobile's Activity feed, unread mention priority
and in-app notification rule apply the same rule.

## Channel access

A lease wakes for a channel's events only when its author is a member, with
one exception: a message that `p`-tags a non-member wakes that non-member when
the channel is listed (open, not unlisted, a stream or forum). Workflow owner
attribution does not count as a mention. The relay checks this when it matches
and again before delivery, so a channel that becomes private or unlisted in
between stops the wake. Delivery also applies the connection gate to the
non-member: a ban on them or their agent's owner stops the wake, and so does
losing community membership or their allowlist entry when the relay requires
one. Private channels, unlisted channels, DMs and system channels still require
membership. Anyone in the community can already read a listed channel with
`REQ`, so the exception wakes no one for content they cannot read.

### Group mentions (`buzz-push-groups`)

Group fan-out is a versioned behavior a lease opts into. While the relay's
`BUZZ_MENTIONABLE_GROUPS` switch and push are both on, the relay advertises
`buzz-push-groups` in NIP-11 and accepts `"groups": true` on lease
subscriptions. The opt-in is the whole lease's: every subscription of a lease
sets it or none does, since a queued wake records its lease, not the
subscription that matched. Each `groups` subscription must also set
`suppress.p_tags_max` to at most 20. A relay that does not advertise
`buzz-push-groups` refuses the `groups` key whenever it is present (true,
false or null), as an unknown field, exactly as a relay without groups does;
clients send it only where advertised. Where it is advertised, a present key
must be a boolean: null is refused.

The relay does not store the opt-in in the lease's subscriptions: it records
the lease generation that opted in (`push_leases.groups_generation`) and
counts the opt-in only while that equals the lease's current generation.
Stored subscriptions stay in the shape every relay version parses, so a
rollback or an older pod keeps matching the lease's ordinary alerts. An older
relay that rewrites the lease bumps its generation without the opt-in, so the
lease falls back to literal matching until the client opts in again.

A lease without `groups` keeps today's matching exactly: literal `p` tags for
`#p` and ignore filters, for the non-member exception, and for the
`p_tags_max` count. A `g` tag never wakes it or counts against it, so installed
clients, which show a mention only when it names them in `p`, see no change.

For a lease with `groups`, a message (kind:9, 40002) or forum post or comment
(kind:45001, 45003), the kinds push admits, that tags a group with
`g` counts every member of the group whose current membership began before
the relay received the message, except its author, as `p`-tagged (NOSTR.md,
Mentionable groups). Those members match `#p` and ignore filters, are exempt
from the [agents-only rule](buzz-v1-activity.md#push) as a tagged reader is,
count toward `p_tags_max` beside the event's own `p` tags (each member the
group adds once), and are woken in a listed channel they are not in
exactly as a `p`-tagged non-member is. Everything else still reads the event as
sent: a lease still needs to be eligible and to pass the event's own read
gates, and leases cannot select by `#g`.

Matching runs in two stages, so an ordinary alert never waits on a group.
The ordinary stage matches every lease that does not wait on a group on
literal `p` tags and queues its wakes. A lease waits on a group only when the
message tags a group push reads, the lease opted in, and a group could wake its
author (they are in the channel, or the channel is listed). An opted-in
outsider in a DM or private channel waits for nothing. With the relay's switch
off, no lease waits and everything matches in the ordinary stage, as on a relay
without groups. In the same transaction that queues the wakes, the ordinary
stage settles each job: it deletes one nothing waits on, and releases one that
a lease waits on to the group stage with the ordinary pass recorded
(`push_match_queue.ordinary_done = true`), even when that pass matched
nothing. The ordinary stage never claims such a job again, so a reclaim after a
shutdown or a lost claim cannot match the ordinary leases a second time: either
the transaction did not commit and nothing was recorded, or the pass is
recorded. A mute lifted since then cannot wake a phone for the earlier message.
Both stages claim through one index, `push_match_queue_due_stage`, keyed on the
stage and then on due order, so a backlog in one stage adds no work to the
other stage's claims.
The transaction also verifies the claim before it inserts anything: it locks
the queue rows of the jobs it names while its claim still holds them, and a
wake for a job it no longer holds is not inserted. A worker that stalled past
its 30 s claim, whose job another worker reclaimed or settled, therefore queues
no wake and settles nothing, and its other jobs proceed.

The final attempt cannot hand a job off: the group stage claims only rows below
the attempt limit, so a released job would be reaped unmatched. On a job's last
ordinary attempt the pass matches every lease on literal `p` tags, the opted-in
ones included, and finishes the job.

The group stage is a second loop on each relay with one batch in flight. It
claims only released jobs, reads the members of the groups they tag once for
the batch, and matches the waiting leases. The ordinary stage never awaits that
read, so a slow read for one community cannot delay another's claims or wakes.
Released work waits in the queue for the group worker, and waiting for it
spends no attempt. Its wakes are inserted under the same claim verification as
the ordinary stage's. Once a job is claimed, a connection checkout failure
counts toward the eight claims shared by both stages, as on main. The
literal-`p` fallback below covers only roster-read failures after the context
has loaded. A failed context load prevents matching, and a failed enqueue can
still prevent delivery, as on main.

The read takes at most 22 members of each mentioned group, and checks in the
same statement that it is a group and not deleted, as delivery does. It does
not read whether the group is mentionable now. Ingest checks that when it
accepts a message, so a match that runs late or is retried still wakes the
members of a group that has since stopped taking mentions or been archived.
Ingest checks it only while its own relay's switch is on. A message accepted
with the switch off and matched by a relay with it on can therefore wake the
opted-in members of a group that was never mentionable, and that group's
members count toward `p_tags_max`, so a large one can suppress the wake of an
opted-in person the same message names in `p`. During a rolling restart, relays
whose switch is still off keep accepting such messages, so this lasts until the
last of them stops and the jobs and wakes they queued are done. Such a message
wakes no one, and gets no preview, from an hour after its signed `created_at`.
A `g` tag that
names a channel other than a group never wakes anyone. Only
members who were in the group when the relay received the message count, and
that applies before the 22 are taken, so people who joined later never use up
a place. Leaving and rejoining moves a member's start to the rejoin, and a
first join is dated when its row is written, so an add that waited on the
channel's membership lock is dated after a message that arrived during the
wait. Because a `groups` subscription's `p_tags_max` is at most 20, a group
that fills those 22 exceeds it even without the author, so a large group costs
no more to match than a small one. The read uses only active non-writer
members, from an index that holds just them, so a group's former members cost
nothing. It has a 2 s deadline covering the connection and the statement. The
statement runs under a matching `statement_timeout`, and a read cut off by the
deadline closes its connection, so a slow read never holds a connection
ordinary wakes need. The group stage is one loop on each relay with one batch
in flight, so there is no second group read beside it.

Whenever the waiting leases cannot get their group pass, they are matched on
literal `p` tags at once, in that same attempt, and the job is retried for the
group pass alone. That happens when the read fails or times out, when the
switch is off on the relay that claims the job (the switch was turned off after
the ordinary stage released it), and on the last attempt. So a direct mention
is never held back by a failing read. With the switch off, or on the last
attempt, the literal match is final and the job is done; otherwise the retry
(the job's eight attempts, two seconds apart) reads the groups again and adds
the group members. The outbox's `(endpoint, event)` key dedupes a later group
match of a lease that was already woken. Retries never run the ordinary stage:
the queue row keeps `ordinary_done`. A relay from before `ordinary_done`
ignores the column, claims every pending row and matches the whole job once;
the outbox dedupes the repeat. Members are read when the event is matched,
usually within seconds of it being stored, but a retry can run later. Someone
who joined or rejoined the group after the relay received the message is not
woken, however late the match runs.

A wake for someone not in the channel is delivered while the channel is still
listed and the stored event mentions them: by `p`, or, for a lease that opted
into groups, by a `g` tag naming a group they were a member of when the relay
received the event. The named channel must be a group that still exists: a
stream tagged as a group, which a relay with the switch off can store, never
counts, and neither does a group deleted since. Delivery reads that one
bounded fact (one key lookup per tagged group, at most 32) only for a
recipient who is not in the channel, so a `g` tag never lets through someone
who is in no group it names, which is more than `p` allows. That read happens
only for a wake on an opted-in lease that matched only through a group, to
someone outside a listed channel, and that path already reads membership, the
channel listing and the event, so it is the same cost class as the `p` path.
Someone who left a tagged group after the message arrived still counts as
having been in it. A channel member's queued wake is delivered while they stay
in the channel, whatever groups they are in.

The worker holds one 30 s claim across up to 16 wakes, so the claim can expire
before a wake's turn comes even when every check is quick. Delivery never fails
a wake after its claim has expired, at either lease check: a wake that must
not be sent (the recipient fails the check, the lease was replaced, the
community is fenced) is failed only while the claim is live. Otherwise it stays
`sending` with an expired lease. If its lease is still current, another worker
reclaims it and the same checks run again. A wake whose lease was replaced, whose
event was deleted, or whose community is fenced is never claimed again: the claim
and the community sweep both join on the current lease generation and endpoint
and on a live event, and the sweep only lists active communities. It stays
`sending` until it expires and is pruned.

#### Known limits

- Someone removed from the group in the seconds before delivery can still get
  the push, but only for a listed channel they can read anyway, or a channel
  they belong to.
- On an opted-in lease, a message that `p`-tags the reader and also tags a
  group of more than 20 people is suppressed, as any hellthread is. Literal
  leases still alert.
- The match queue's claim filters on `community_id`, which is not in the stage
  index. A community with few due jobs can walk other communities' due rows in
  the same stage while it looks for its own.
- Every claim of a wake counts as a delivery attempt, including one that expired
  before the wake's turn. Expired claims alone never fail a wake: the limit of 8
  is read only after the gateway answers 503 or 429, times out or cannot be
  reached. A wake at the limit is then failed on that first gateway error, and
  one below it waits longer before its retry. Unreached wakes sort ahead of
  newer ones in the next claim, so more than one or two expiries is unlikely.
- The 22-member read filters on membership start inside the index walk, so a
  group with very many members who joined after the message scans past them.
  That is rare: matching runs within seconds of receipt and a retry within
  minutes, so few people can have joined in between, and the 2 s deadline
  bounds the cost anyway.
- The membership start is stamped with the database clock and the message with
  the relay's clock. A skew between them moves the cutoff by the skew, and a
  join within that margin of a message can go either way. Hosts keep the two
  within milliseconds, so this affects only a join landing at the same moment
  as a message.
- Delivery reads only the current membership row. A recipient outside the
  channel who left a tagged group and rejoined it after the relay received the
  message, whether in the seconds between match and delivery or earlier, has a
  new start after the message, so delivery drops a wake for a message from
  their earlier membership (a channel member still gets it). This is rare and
  errs strict.
- A lease replaced in the seconds between the two stages is matched by the
  group stage on its current subscriptions, if it opted in and waits, instead
  of by the ordinary stage.
  A lease that opted in and was replaced by one that did not, in that same
  window, is matched by neither stage: the ordinary stage skipped it because
  it waited, and the group stage no longer sees a lease that waits. It can
  miss even a direct `p` mention of that message.
- While a read keeps failing, an opted-in lease that a message `p`-tags
  directly is woken on the literal match even when the tagged group would have
  suppressed it for exceeding `p_tags_max`.
- Each group-stage retry after a deferral runs the literal match again for the
  waiting leases, and a deferral leaves nothing recording that it already ran.
  A waiting lease whose subscriptions changed in between (a mute lifted, say)
  can be woken on literal `p` for the earlier message on a retry. The same class
  exists on main, where a retry rematches the whole job. Closing it would need a
  new queue column.

## Preview selection

A v2 phone opting into suppression uses the authenticated
[push preview lookup](buzz-v1-activity.md#push-preview-eligibility) to narrow
the messages it fetched after a wake. The phone may preview any returned
message it has not already shown. If the lookup fails or returns no IDs,
the phone must leave the message preview empty.

The relay excludes pending, claimed and failed wakes. A phone that checks
before completion may get no preview. A retry can end without confirmation
from the gateway. A returned ID therefore proves neither acceptance nor
delivery. The wake carries no message ID, so the phone cannot tell which
message triggered it. Neither the gateway nor the push provider receives
candidate IDs.

For a listed channel the reader is not in, the lookup returns only messages
that mention the reader: directly, or through a group if the lease opted into
groups. The
[activity API](buzz-v1-activity.md#push-preview-eligibility) says which group
mentions count.

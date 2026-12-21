# Buzz push notes

Push is experimental. These notes capture current decisions; we will write a
stable specification after validating the design through launch and use.
[NIP-PL](nips/NIP-PL.md) is background, not the current Buzz contract.

- Relays advertise `buzz-push-v1`, never `nip-pl`. Updated clients require it.
- Compatible changes keep the capability name. Incompatible behavior that
  clients must distinguish gets a new version.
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
`buzz-push-groups` refuses `groups`; clients send it only where advertised.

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
(kind:45001, 45003), the kinds push admits, that tags a mentionable group with
`g` counts every member of the group whose current membership began before
the relay received the message, except its author, as `p`-tagged (NOSTR.md,
Mentionable groups). Those members match `#p` and ignore filters, count toward `p_tags_max` beside the event's own `p` tags (each member
the group adds once), and are woken in a listed channel they are not in
exactly as a `p`-tagged non-member is. Everything else still reads the event as
sent: a lease still needs to be eligible and to pass the event's own read
gates, and leases cannot select by `#g`.

Matching runs in two stages, so an ordinary alert never waits on a group.
First every lease that does not wait on a group is matched on literal `p` tags
and its wakes are queued. A lease waits on a group only when the relay's switch
is on, the message tags a group push reads, the lease opted in, and a group
could wake its author (they are in the channel, or the channel is listed). An
opted-in outsider in a DM or private channel waits for nothing. Only then does
the relay read group members, once for the batch, and only if some lease
waits. When none does, there is no read.

The read takes at most 22 members of each mentioned group, with the group's
eligibility (mentionable, unarchived, undeleted) in the same statement. Only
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
ordinary wakes need. The matcher is a single serial loop on each relay, so
there is no second group read beside it.

If the read fails or times out, the leases that waited are not matched on that
attempt, and the job is retried for them alone. The retry does not match the
other leases again: the queue row records that the ordinary pass is done
(`push_match_queue.ordinary_done`), even when it matched nothing. So a mute
lifted between attempts cannot wake a phone for the earlier message. Retries
are bounded (the matcher's eight attempts). On the last attempt the opted-in
leases are matched on literal `p` tags instead, so a direct mention is never
lost to a group read that keeps failing. The group read can slow only the
group work. It can delay the group wakes up to the retry limit, and it can
never drop one without the literal fallback running. A relay from before
`ordinary_done` ignores the column and matches the whole job again; the outbox
dedupes the repeat. Members are read when the event is matched, usually
within seconds of it being stored, but a retry can run later. Someone who
joined or rejoined the group after the relay received the message is not
woken, however late the match runs.

A wake for someone not in the channel is delivered while the channel is still
listed and the stored event mentions them: by `p`, or, for a lease that opted
into groups, by a `g` tag naming a group they were a member of when the relay
received the event. Delivery reads that one bounded fact (one key lookup per
tagged group, at most 32) only for a recipient who is not in the channel, so a
`g` tag never lets through someone who is in no group it names, which is more
than `p` allows. Someone who left a tagged group after the message arrived
still counts as having been in it. A channel member's queued wake is delivered
while they stay in the channel, whatever groups they are in.

#### Known limits

- Someone removed from the group in the seconds before delivery can still get
  the push, but only for a listed channel they can read anyway, or a channel
  they belong to.
- On an opted-in lease, a message that `p`-tags the reader and also tags a
  group of more than 20 people is suppressed, as any hellthread is. Literal
  leases still alert.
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
- Someone who left a tagged group and rejoined it in the seconds between match
  and delivery has a new start after the message, so delivery drops their wake
  (a channel member still gets it).

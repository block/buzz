NIP-LM
======

Live Mention Subscriptions
--------------------------

`draft` `optional` `relay`

A client that follows mentions of some pubkeys can ask for them live, across
every channel it may read, with one REQ. Without this, a REQ with `#p` and no
`#h` receives only community-global events live, so a client has to poll.

## Discovery

A relay that serves this lists `buzz-live-mentions` in `supported_extensions`
of its NIP-11 document and adds a `live_mentions` object:

```json
{
  "version": 1,
  "marker": { "tag": "t", "value": "buzz:mentions" },
  "kinds": [9, 40003, 40007, 46010],
  "max_p_values": 256,
  "max_subscriptions_per_connection": 4,
  "max_history_limit": 200
}
```

A relay that also lists `buzz-mentionable-groups` (mentionable groups: a
message that carries `["g", "<group id>"]` notifies the group's members) adds `reader_groups` to the descriptor, the opt-in for
reading the mentions of the reader's groups (see "Mentions through your
groups"):

```json
"reader_groups": {
  "marker": { "tag": "t", "value": "buzz:mentions-groups" },
  "kinds": [9, 40002, 40003, 45001, 45003]
}
```

A relay with group mentions off leaves `reader_groups` out.

A client MUST NOT send the marker to a relay that does not list the
extension. A relay without this extension treats `#t: ["buzz:mentions"]` as an
ordinary tag constraint, which matches nothing; it sends no error. (The
`unsupported:` CLOSED below comes only from a relay that has this extension
and has serving turned off.)

## The subscription

The opt-in is a `#t` value, as for the `#t: ["system"]` opt-in of
[NIP-CL](NIP-CL.md). A REQ opts in with one filter that:

- carries `#t` containing `buzz:mentions`;
- has `kinds` listing only values from the advertised `kinds`;
- has `#p` with 1 to `max_p_values` pubkeys; and
- has no `#h`, `ids` or `search`.

```json
["REQ", "mentions", {"kinds": [9, 40003, 40007, 46010], "#p": ["<pubkey>"], "#t": ["buzz:mentions"], "since": 1760000000}]
```

The relay removes the marker before it matches events, because events do not
carry it. Any other `#t` value stays a constraint on the events. `since` and
`until` work as in NIP-01. `limit` does too, except that the relay clamps it to
`max_history_limit` (a missing `limit` is that value too): see "Limits and
costs".

The REQ is the only filter of its subscription. A REQ that mixes this filter
with any other, or that breaks a rule above, or that exceeds a limit, ends
with `["CLOSED", <sub id>, "invalid: ..."]` or `"restricted: ..."` and
registers nothing. A relay that has this extension but has serving turned off
(and so does not list it in NIP-11) answers a marked REQ with
`"unsupported: live mention subscriptions are not enabled"`.

A connection may hold `max_subscriptions_per_connection` such subscriptions at
once. A REQ with an ID already in use replaces that subscription and does not
count twice.

Filters without the marker behave as before.

## What is delivered

Live: each event of the listed kinds that has a `p` tag naming one of the
filter's pubkeys, from every channel the reader may read. An event of those
kinds with no channel (a community-global event) is delivered too, because
history returns it for the same filter; it follows the relay's rules for
community-global events.

History: the same filter, without the marker, in the same REQ. The relay
registers live delivery before it reads history, so no mention falls between
the two, then sends EOSE, as NIP-01 does. As in any NIP-01 REQ, this
overlaps: a live EVENT can arrive before EOSE, and an event committed while
history is read can arrive in both history and live. A client MUST
deduplicate by event ID across history and live.

"May read" is the set that history uses for the same filter: the channels the
reader has access to, narrowed to a scoped token's channels. So an addressed
subscription receives nothing from a private channel the reader is not in, a
named-only channel such as a system channel, or an unlisted open channel.
The relay checks this for every delivery, so a removal ends delivery as soon
as the relay's caches see it (see below).

Outside that overlap, a live event is delivered once to each subscription ID.
The same event can reach one connection through several subscription IDs,
once for each.

## Mentions through your groups

A person can be mentioned through a group they are in: a message carries
`["g", "<group id>"]` and notifies the group's members (the
`buzz-mentionable-groups` extension). A client reads those mentions with the same filter
and a second `#t` value, `buzz:mentions-groups`, beside `buzz:mentions`. It
asks for "mentions of me", and the relay resolves the groups; the client
neither tracks which groups it is in nor subscribes per group.

The filter is the one above, with these differences:

- `#t` contains `buzz:mentions-groups` as well as `buzz:mentions`. The second
  value is valid only beside the first.
- `#p` is exactly one value, the authenticated pubkey, and there is no `#g`.
- Every other constraint of the filter (`authors`, `#e` or any other tag, an
  extra `#t` value beside the markers, `since`, `until`) applies to both sides,
  in history and live. Only `#p`, which names the reader, and the markers are
  not a constraint on the events. `limit` caps the history page only; live
  delivery has no limit.
- `kinds` may be the union of the descriptor's `kinds` and
  `reader_groups.kinds`. Each side reads only its own kinds: the `#p` side the
  descriptor's `kinds`, the group side `reader_groups.kinds`.
- The relay must have group mentions on, which it states by listing
  `buzz-mentionable-groups` and `reader_groups` in its descriptor. With them
  off it refuses the pair, so that the client is not left with a subscription
  that never delivers: a REQ gets `["CLOSED", <sub id>, "unsupported: group
  mentions are not enabled"]` and `POST /query` gets HTTP 400 with the same
  text. See "When the pair is refused" below. `buzz:mentions-groups` alone is
  then an ordinary `#t` value.
- A connection whose token is limited to some channels is refused with
  `"restricted: ..."`: which groups the token's owner is in is not for a
  channel-scoped credential to learn.

```json
["REQ", "mentions", {"kinds": [9, 40003, 40007, 46010], "#p": ["<pubkey>"],
  "#t": ["buzz:mentions", "buzz:mentions-groups"], "since": 1760000000}]
```

The relay delivers, from channels the reader may read, the events of the `#p`
side that `p`-tag the reader and the events of the group side that `g`-tag a
group the reader is a member of. A group mention counts for a reader only if
the relay received it during the reader's current membership of the group,
which begins at their most recent join. (For a reader who left and rejoined
before the relay recorded rejoins, it begins at their first join until they
next rejoin.) Joining a group never brings in its
earlier mentions, and leaving and rejoining moves the start to the rejoin: what
the relay received while the reader was not a member never counts. A mention
that `p`-tags the reader is not affected. A group counts whether or not it is
mentionable now, so mentions already received stay when `mentionable` is
turned off. Nothing is written per member when a message is sent. History can
include events stored before a group became mentionable, or while group
mentions were off, that carry a `g` for it; every event still comes from a
channel the reader can read. A message does not mention its own author: the
reader's own messages are not part of the group side, however many groups they
share with it.

History reads both sides as one page, ordered `created_at` descending then
`id` ascending and cut at the limit, with each event once, so paging with
`until` plus `before_id` works as for the plain filter. Every constraint of
the filter, an extra `#t` value included, is applied before each side's page is
cut, so a page is short only when no older event matches. The group side is
always bounded in time: it reads from the filter's `since`, or from seven
days before the read when the filter has none. A client that wants older group
mentions sends its own `since`; the `#p` side has no such bound. A reader in
more than 1024 groups is refused with `"restricted: ..."` rather than read in
part.

Live delivery gives an event of the group side to the reader only if it
counts for the reader through one of the event's groups, as above. The relay
reads membership when it delivers the event, so a reader who has left the
group by then does not get it, and one who joined before the relay received it
does. The subscription stays open either way: nothing is closed when a group
is left. The relay finds an event's group members apart from its ordinary
delivery, so a group mention can arrive a little after a `p` mention sent at
the same time; an event that mentions the reader both ways is delivered once,
as a `p` mention.

History may read membership with a delay of up to 10 seconds. Leaving a group
takes its earlier group mentions out of history too, after that delay, and
joining one adds none from before the join, while the mentions that `p`-tag
the reader stay. A mention received just after a join can be missing from a
history page read within the delay, and from live delivery if the subscription
was not yet live when it arrived; the next periodic read finds it, if it
overlaps the previous one (see "How far back to read"). A client that keeps
what it has already received, and reads history only to catch up, does not
lose the mentions of a group it leaves.

`POST /query` honors the same marker pair, as a history read only, with the
same validation and the same page. A `limit` above the relay's
`max_history_limit`, or none, is clamped to it, so a client tells a full page
from a short one by the smaller of the two. A client uses it for the periodic
read below and, once a page is full, to page back.

### When the pair is refused

`unsupported:` is final for that connection, because a relay process decides
once, at start, whether group mentions are on: repeating the same REQ there
gets the same answer. A client that is refused, by a REQ or by `POST /query`,
MUST keep the reader's direct mentions working, from its last valid cursor: it
sends the REQ again with `buzz:mentions` alone, and reads history with neither
marker (`POST /query` does not know `buzz:mentions` alone). Both take only the
descriptor's `kinds`, so `[9, 45001]` becomes `[9]`, and a filter left with no
kinds is not sent. If the filter has other tag constraints, a page of that
history can be short although older events match, so the client SHOULD leave
them out of the request, page as usual and apply them itself. It has no live
group mentions until it connects again and finds `reader_groups` advertised.
It then returns to the pair and reads the group history of the gap.

A relay from before this extension does not know the second marker and reads it
as a tag constraint that no event satisfies, so it cannot refuse the pair. That
is why the whole fleet runs this code before group mentions are turned on (see
"Deployment").

## Readiness and link loss

Before the relay replays history it confirms that live delivery is in place on
every node-to-node link it needs. If it cannot, it sends `["CLOSED", <sub id>,
"error: live mention delivery unavailable"]` and no history, so that a client
does not take a replay with a gap behind it as complete. It sends the same
`CLOSED`, with no `EOSE`, whenever it cannot read that history completely,
including when the read runs out of time (see the costs below). The client
may send the REQ again.

Some losses after EOSE the relay can see and ends the subscription or the
connection for, so the client replays history from a `since` before the loss:

- A lost link to its message bus: `["CLOSED", <sub id>, "error: live delivery
  interrupted; resubscribe"]` for every subscription whose delivery was
  confirmed before the loss. A subscription confirmed after the link came
  back, including one that replaced a closed subscription of the same ID, is
  not affected. A CLOSED refers to the subscription that existed when the
  relay ended it, never to a later one with the same ID. If the relay cannot
  queue the CLOSED it ends the connection instead.
- A live mention frame that the relay cannot queue to the client because its
  send buffer is full ends that subscription: the relay sends nothing more
  for it and, once the buffer has room, `["CLOSED", <sub id>, "error: live
  delivery interrupted; resubscribe"]`. The connection's other subscriptions
  are not affected. If no room comes within 2 seconds the relay ends the
  connection instead, as it does for a history EVENT or the EOSE of the
  replay that still finds no room after waiting 2 seconds. Either way the
  client replays history when it resubscribes.

Other losses are not signalled. When the relay's own delivery falls behind (it
lags the message bus, a delivery queue is full, or a delivery runs past its
time bound) it drops events from other nodes, and group mentions from any
node, without telling any subscription, and a mention it failed to publish to
its other nodes is lost the same way (see below). A mention is also dropped for
one reader if the relay cannot check that reader's access to its channel. All
of this holds for direct and group mentions alike. A client MUST therefore keep
a periodic read of history for the same filter as a safety net, deduplicating by event ID. That
read is a REQ or a `POST /query`, and it MUST leave the `buzz:mentions` marker
out of its filter, with one exception: `POST /query` understands the pair
`buzz:mentions` plus `buzz:mentions-groups` (see "Mentions through your
groups"). Otherwise only a WebSocket REQ understands the marker, and `POST
/query` treats it as an ordinary `#t` constraint that no event satisfies, so
the read would return nothing. A client that reads group mentions MUST read
history with the pair, since without it the read would miss the group side.

After a `["CLOSED", <sub id>, "error: live mention delivery unavailable"]`
or an `error: live delivery interrupted; resubscribe`, or after its
connection ends, a client MUST resubscribe with jittered, capped exponential
backoff, so that a fleet-wide reconnect does not arrive at once, and rely on
its periodic history read until the new subscription is live. Live mentions
can stay unavailable for as long as the relay's read replicas lag (see the
costs below), so a client MUST NOT stretch that read while it has no live
subscription.

### How far back to read

`since` compares an event's own `created_at`, and a relay accepts an event
signed up to 900 seconds before it arrives. A lost mention can therefore look
older than the loss, and a `since` just before the loss would skip it.

- A read with both markers, live or `POST /query`, MUST set `since` at least
  1000 seconds before the point it catches up from: for the replay of a new
  subscription, the moment the previous one was closed or its connection
  ended; for a periodic read, the start of the previous complete periodic
  read.
- For a read of direct mentions only, the same overlap is RECOMMENDED, for the
  same reason.

A replay that goes back from the disconnect recovers what was sent while the
client was away. It can miss an event the relay lost without a signal before
that, or one still waiting in a delivery queue when the connection ended. The
periodic read finds those, so its starting point is a cursor of its own: the
start of the last periodic read that the client paged to the end. Until there
is one, the cursor is the moment the client began its first sync of the
filter, not the first tick of its timer. A client that reads group mentions
advances the cursor only with a complete read of the pair; a read of direct
mentions alone, as when the pair is refused, leaves it where it was. Such a
client MAY keep a second cursor for its direct reads, so they do not grow while
the pair is refused. The client keeps the cursor when it disconnects or
replaces a subscription, and a subscription's replay, or a REQ that asks for no
history (`limit` 0), MUST NOT advance it.

A client deduplicates what it reads twice by event ID.

## Limits and costs

- At most 256 `#p` values per filter and 4 such subscriptions per connection.
  These are independent of the relay's other subscription limits.
- Mentions are delivered through a dedicated index, so one subscription costs
  one index entry per (kind, pubkey), at most 1024 per filter.
- A relay that holds an addressed subscription receives every mention of the
  listed kinds in the communities of those subscriptions, and drops the ones
  nobody on it asked for before it queues them.
- Each such REQ replays at most `max_history_limit` events (200 on a relay
  with the default 1000-frame send buffer; less if the operator configures a
  buffer under 1000, never more), newest first. A `limit` above it, or none,
  is clamped to it, like any NIP-01 relay clamps. The cap is headroom, not an
  exact fit: it keeps the replays of the subscriptions a connection may hold
  well inside the send buffer that the connection's other backfills share, and
  a replay frame that still finds the buffer full waits for room (see above)
  before the connection ends. A client that gets a full page keeps the live
  REQ open and reads the history separately, with `POST /query` requests. For
  the plain filter they leave out the `buzz:mentions` marker; to read group
  mentions they keep both markers, `buzz:mentions` and
  `buzz:mentions-groups`. A REQ would not do: with no `#h` it also delivers
  live events, which can arrive among its page before EOSE. The
  first query uses the same `since` as the marked REQ. Each later one adds
  `until` set to the `created_at` of the previous history-only page's last row
  and `before_id` set to its `id`. A cursor never comes from a REQ's frames: a
  live EVENT taken as the last row would skip the rows between it and the real
  one. The last row is the last in the order received: the oldest `created_at`
  and, among rows with that `created_at`, the highest `id`. `before_id` is 64
  hex characters; both fields go in the filter object, and `before_id` without
  `until` is rejected. `until` alone includes its own second, so
  timestamp-only paging could return the same full page again. The client
  repeats from the last row of each page and stops on a short page,
  deduplicating by event ID.
- Each such REQ reads its history only from a database replica that has
  replayed every write committed before live delivery was in place, so a
  lagging replica cannot drop a mention from both the history and the live
  stream. This can add up to about two of the relay's replica heartbeat
  intervals to the history page during a reconnect. When no such replica is
  available in time, the relay does not fall back to its primary database: it
  ends the subscription with the retryable `CLOSED` from "Readiness and link
  loss", and the client resubscribes with backoff. A relay with no replica
  reads its primary, as for every other read.

## Limits of this extension

- It is available on WebSocket REQ only, except that `POST /query` honors the
  pair `buzz:mentions` plus `buzz:mentions-groups` as a history read. COUNT,
  and `POST /query` without that pair, treat `buzz:mentions` as an ordinary
  `#t` value.
- Revocation is bounded by the relay's caches: a removed channel member can
  receive a mention for up to 10 seconds on a node that missed the
  invalidation, and for up to 1 second after an open channel becomes unlisted.
- A mention the relay failed to publish to its other nodes is not retried and
  nothing tells the client: a client on another node finds it on its next read
  of history.

## Deployment

All relays publish each mention to its community's addressed topic, whether or not they
serve the extension. Roll out in two steps:

1. Deploy the publishing code to every relay.
2. Set `BUZZ_LIVE_MENTIONS_ENABLED=true`. This turns on serving and the NIP-11
   advertisement.

If a relay serves the extension while another still runs older code, mentions
posted through the older relay reach clients only after a read of history.

Group mentions are turned on separately, with `BUZZ_MENTIONABLE_GROUPS=true`,
and only once every relay runs code that knows the marker pair. Change it on
all relays in a short window. While they disagree, a client gets group mentions
from one relay and is refused by the next, so they can come and go as it
reconnects.

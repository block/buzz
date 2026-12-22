# Private activity and read-state accessory API

`BUZZ_V1_ENABLED=true` opts into `/buzz/v1`; it is disabled by default.
Conversation history, live events, edits and deletion remain Nostr-authoritative.
This API neither replaces Nostr reads nor writes artificial signed events.
Legacy NIP-RS continues unchanged and is never read by the relay (see
[Moving over from NIP-RS](#moving-over-from-nip-rs)).

## Discovery and identity

On a known community host, NIP-11 (`GET /` with `Accept:
application/nostr+json`, or `GET /info`) includes `buzz_v1` only when enabled:

```json
{"buzz_v1":{"version":2,"base_path":"/buzz/v1","retention_seconds":2592000,
"max_rows":500,"max_intents":100,"eligible_kinds":[9,40002,45001,45003]}}
```

Version 2 is the contract below, and it stays 2: the relay adds to it and
never changes or removes what it defines, so a client built for version 2
keeps working against every later relay. The relay names each addition in
NIP-11 `supported_extensions` (see [Compatibility](#compatibility)). It lists
[`buzz-v1-thread-follow`](#thread-follows), [`buzz-v1-follow-sync`](#follow-sync)
and [`buzz-v1-carry-state`](#writes) wherever it serves `/buzz/v1`, and [`buzz-v1-read-state-signal`](#read-state-signal)
once the operator enables it ([Rollout](#read-state-signal-rollout)). Version 1
(`/me/sidebar`) was never used by a released client and is gone; a client that
finds a version other than 2 shows no read state. Use the requesting origin
plus this relative prefix. Discovery is a configured
capability, not a promise that the next request cannot fail. Unknown hosts and
disabled deployments omit it, and a disabled deployment does not mount
`/buzz/v1` at all. Absence means read state is unavailable, not that everything
is read: show no count rather than zero, and keep unsent intents. A client may
also speak NIP-RS, which the relay still serves, but the two never synchronize;
buzz-app uses v1 only.

Every API request requires NIP-98, including on development relays. Sign the
exact externally addressed URL, including the encoded query, and method. POST
also requires the SHA-256 payload tag for the exact body bytes. Each retry needs
fresh authorization; replay protection is shared with the bridge. Applicable
NIP-FI admission is enforced and its asserted key must match the request signer.
The host chooses the community; the signer chooses `/me`. NIP-OA admission does
not grant access to the owner's personal state. Relay membership, bans and
resource access are enforced; moderation timeouts do not prohibit reading.

Responses produced by the v1 handlers are `Cache-Control: private, no-store`.
Application errors (including NIP-98 failures with NIP-FI Off or Shadow) use
`{"error":{"code":"invalid_request","request_id":"..."}}`, with 400 invalid,
401 unauthorized/replay, 403 forbidden, 404 unavailable capability/host/path,
429 rate limited or 503 temporarily unavailable. Application 429/503 errors
include `Retry-After`. When NIP-FI restricts (Enforce or DenyProtected),
admission failures instead preserve
the shared [NIP-FI HTTP denial contract](nips/NIP-FI.md): status, fixed plaintext
body, `Content-Type` and (for 401) `WWW-Authenticate: Nostr`. The v1 handler adds
`private, no-store` without changing those fields, unlike the bridge's direct
passthrough. Denials from the outer shared router middleware use its common
response policy, not the v1 handler's cache or JSON policy.
Unknown request fields are rejected. Never turn a transport failure into read.

## The list

`GET /buzz/v1/me/activity` returns one person's conversations and threads as
rows of one shape, newest first. It
is what a sidebar, an inbox and a threads view read. Mentions are a feed of
their own, `GET /buzz/v1/me/mentions` (below). A row carries only what
those views draw; filter and re-sort the rows on the client.

| Parameter | Meaning |
|---|---|
| `kinds` | Comma-separated: any of `channel`, `dm`, `solo`, `thread`. Default: all four. |
| `limit` | Rows per page, 1–500, default 100. A view that shows the whole list asks for 500. |
| `before` | The `next` cursor of the previous page. Valid only with the `kinds` it came from. |
| `since` | The `marker` of an earlier read: only what changed. Not combinable with `before` or `limit`. |

```json
{"rows":[{"kind":"thread","id":"<root id>","channel_id":"<uuid>","root_id":"<root id>",
   "at":1731550000,
   "preview":{"id":"<64-hex>","pubkey":"<64-hex>","created_at":1731549990,
     "text":"first 256 characters"},
   "unread":true,"state":"default",
   "read_through":{"id":"<64-hex>|null","at":1731549000},"unread_from":"<64-hex>|null"}],
 "removed":[{"kind":"channel","id":"<uuid>"}],
 "totals":{"channel":2,"dm":0,"solo":0,"thread":1,"mention":1},
 "next":"<cursor>|null","marker":"<opaque>|null","reset":false,
 "unread_mentions":null}
```

### Rows

| `kind` | `id` | Listed when | `preview` |
|---|---|---|---|
| `channel`, `dm`, `solo` | channel UUID | you are a current member of the channel. `dm` is a DM channel, `solo` a channel labelled `buzz.solo`, `channel` the rest | newest top-level message |
| `thread` | root event id | the thread has a reply that earns attention, its channel is one you are in, and you are part of it: you replied, or a reply that [earns attention](#what-earns-attention) answered your message, tagged you, or arrived in a DM you are in, within the last 30 days; or you followed it, muted it or flagged it unread | newest reply |
| `mention` | the mentioning event id | a message of an eligible kind in a channel you are in tags you with `p`, or tags with `g` a group you are in now ([group mentions](#group-mentions)), arrived within `retention_seconds`, is not deleted, is not yours and [earns attention](#what-earns-attention) | the message itself |

`root_id` is present on thread rows and on mentions inside a thread. Names,
types, membership lists and archived state come from Nostr channel metadata,
not this API.

- **`preview`** is what to show. For a conversation it follows the channel
  window's rule: a message with no parent, or a depth-1 reply broadcast to the
  channel; for a thread, its newest reply. A message tagged
  `["audience","agents"]` is never a conversation's or a thread's preview. The
  latest edit of a conversation's preview is applied to its text; a thread's
  preview is the reply as stored. `preview.created_at` is the author's time,
  for display only. A deleted message is never returned: the row falls back to
  the previous one, or `preview` is null.
- **`at`** is the sort key: the relay's arrival time, in Unix seconds, of the
  message in `preview`. A conversation with no such message carries its
  creation time. A reply inside a thread moves the thread's row, not its
  conversation's. To also move a conversation up when one of your threads in
  it gets a reply, take the later of its `at` and its thread rows' `at`;
  thread rows carry `channel_id`.
- **`unread`**
  - conversation: someone else's message arrived after your read position, or
    you flagged it unread. Only a message that could be its preview counts, so
    a reply that is not broadcast never makes a conversation unread. Neither
    does a broadcast reply that is the newest message from someone else once
    your read position in its thread has reached it: reading it in its thread
    reads the conversation, without moving the conversation's position. A newer
    message from someone else is unread as usual. The preview itself can be your
    own, when the relay sent it for you at its
    [scheduled](#scheduled-messages) time or an agent wrote it
    ([relayed](#relayed-messages)).
  - thread: someone else's reply arrived after your read position, and you
    were last part of it (posted, were replied to, were tagged, or were a
    member of its DM, on a reply that [earns attention](#what-earns-attention))
    within 30 days, or you follow it, however long ago that was. Or you
    flagged it unread.
  - mention: it arrived after the read position of the channel timeline or
    thread it is in, and was not read on its own (`mark_read`). Marking that
    scope read reads its mentions, whether they tag you or a group you are in.
  - A `muted` conversation or thread is never unread. A mention row inside it
    is still unread and still counted: a mention gets through a mute. Muting a
    conversation does not mute its threads; in a muted DM, thread replies that
    earn attention still make their thread unread and count in `totals.thread`.
- **`state`** is `default` or `muted`. A thread you unfollowed is `muted`; one
  you follow is `default`.
- **`follow`** is `"followed"` on a thread you follow, and on a mention of you
  in one of its replies, and absent otherwise. A mention on the thread's root
  message, which is not a reply, carries none. A client that predates follows
  sees only a `default` thread.
- **`read_through`** is where you left off: `at` is your read position in
  the scope, in Unix seconds of relay arrival like the row's `at` (rounded
  down, so a message of that same second may be read or not), floored at
  the moment your account started; `id` is the message the position was read
  through. Everything in the scope that arrived after the position is unread.
  `id` is null when the relay does not know that message: the scope was never
  marked, the position is the floor, or "mark unread from here" moved it back.
- **`unread_from`** is the message "mark unread from here" named, while the
  read position still sits just before it; otherwise null.
- Neither id is checked against deletion: either can name a message that has
  since been deleted. Mention rows have neither field.

### What earns attention

A message earns attention unless it is tagged `["audience","agents"]`: a
message meant only for agents, such as coordination between them. One that
earns none is stored, delivered and shown like any other. It never makes a
conversation or thread unread or becomes its preview, is never a mention row
or counted in `totals.mention`, and does not bring back a hidden DM (NIP-DV).
That holds even when it tags you: agents use this tag exactly when people need
not look. Any other `audience` value, or none, is for everyone. A reply for
agents only does not make anyone but its author part of its thread: tagging
you, answering your message, or arriving in a DM you are in puts no thread on
your list.

The relay decides this in one place (`buzz_core::attention::earns_attention`,
with its SQL twin in `crates/buzz-db/src/store/activity/attention.rs`), so
conversation and thread rows, mentions, thread membership and DM resurfacing
cannot disagree, and a later signal is added there. A client applying live
events to its rows uses the same rule (below). An agents-only reply can
still wake a phone unless [agents-only filtering](#push) is enabled and
the lease opts in. A direct mention in a reply still qualifies.

A row has no mention count. To mark a conversation or thread as holding an
unread mention, look at the unread mention rows: each carries `channel_id`, and
`root_id` when it is inside a thread.

Nothing is unread before your account starts. Your first request to this API
starts it; every read position is floored at that moment, so a scope you never
marked counts only what arrived afterwards.

### Order and paging

Rows sort by `at` descending (compared at microsecond resolution),
then conversations before threads, then `id`. `next` is null on
the last page. A page is cut short of `limit` when it would exceed the response
size; follow `next`.

Pages are separate snapshots: a row that moves up while you page can be missed
or seen twice. Page to fill a view; use `since` to stay current.

### Mentions

`GET /buzz/v1/me/mentions` is the mention feed: rows of the list's shape with
`kind` `mention`, newest first by arrival.

| Parameter | Meaning |
|---|---|
| `limit` | Rows per page, 1–500, default 100. |
| `before` | The `next` cursor of the previous page. Valid only with the `unread` it came from. |
| `unread` | `true`: only unread mentions. |

```json
{"rows":[{"kind":"mention","id":"<event id>","channel_id":"<uuid>", ... }],
 "next":"<cursor>|null"}
```

The feed is read when a person opens it, and paged as they scroll. It has no
`marker`, no `totals` and no `since`. A mention is a message, and a
connected client already receives it as an event; whether it is unread changes
only when a read position moves or a mention is read or unread on its own,
which the client that did it knows and other devices learn from the
`unread_mentions` of their next `since` read
([Staying current](#staying-current)).

A page examines at most 2,000 of the person's mentions. With `unread=true`, or
when many of them cannot be shown (deleted, or in a channel the person left),
a page can come back short, or empty, with a `next`: follow it. `next` is null
only at the end of the feed.

#### Group mentions

A mention is a `p` tag naming you, or a `["g", <group channel id>]` tag naming
a group you are in. The relay counts a `g` tag for a reader who is an
active member of that group (not a `writer`) when the read runs, and only if it
received the message during their current membership, which begins at their
most recent join. Nothing is written per member when the message is sent.
Joining a group never brings in its earlier mentions: someone who joins sees
only the mentions received since, within `retention_seconds` and in a channel
they are in. Leaving and rejoining moves the start to the rejoin, and someone
who leaves stops seeing the group's mentions. Whether the group may be
mentioned now does not matter: turning `mentionable` off stops new group
mentions only, and the ones already received stay.

Group mentions follow the rules of `p` ones: an eligible kind, a channel you
are in, not yours, not deleted, within retention, and
[earning attention](#what-earns-attention). A message that tags you and your
group is one mention. Only a message of the kinds that mention people can
mention a group: any other kind keeps `g` for its own use.

They count only while the relay's `BUZZ_MENTIONABLE_GROUPS` switch is on. With
it off, every read here is what it was before groups.

A group mention is read on its own with `mark_read`, as a `p` one is. It has
no `event_mentions` row to stamp, so the relay keeps your read marker for it in
`group_mention_reads`, written only when you read that one message; "mark unread
from here" takes the markers back like a `p` mention's `read_at`. Reading the
channel or thread through a later message clears it with no marker, as for `p`.
A marker goes with its message, as a `p` mention's row does: when the message
is purged, replaced by a newer version, or erased with its author's content.

The mentions feed of the bridge (`feed_types: ["mentions"]`) lists group
mentions too, with the same switch: the events that tag a group you are a
member of now and was when the relay received them, in a channel you can
access, in the same kinds as its `p` mentions, not your own and not deleted. It
reads them back no further than `since` or the retention window, whichever is
later, and lists a message that tags you and your group once. With no `since`,
the group branches are floored at the retention window and the `p` source is
not.

The group source is bounded as the `p` one is: it shares the 2,000-mention
scan bound, always reads a time window (the retention window, or the account's
start for the unread total), and names at most 32 groups per statement, in up
to four statements. A person in more than 128 groups gets mentions of their
128 most recently joined (by the time they first joined each group; a rejoin
keeps it).

`group_mention_reads` is a new, empty table with two indexes: its primary key,
`(community_id, actor, event_id)`, by which a read looks a marker up and "mark
unread from here" scans only the person's own markers, and
`idx_group_mention_reads_community_event` on `(community_id, event_id)`, by
which removing a message removes its markers. No index is built on an existing
table, and the group source reads `events` through its existing `tags` GIN index
(`idx_events_tags_gin`), so there is nothing to prebuild. Only a relay with
`BUZZ_MENTIONABLE_GROUPS` on writes it. Like `event_mentions`, it is not pruned
by age: rows go with their message, the person (account deletion) or the
community. It holds one small row per group mention a person read one by one,
where `event_mentions` holds a row for every person tagged in every message.

### Totals

`totals` is the number of unread rows of each kind over the whole set,
whatever the filter and page. `totals.mention` is your unread mentions, and
stops at 99. The totals leave out every row, mention included, in an archived
channel or in a DM you hid (NIP-DV). Those rows are still listed, with their
own `unread`, so a view that shows them can still mark them; only the badge
skips them. A hidden DM that a new message brings back counts again. It
comes with a first page of the list (no `before`) and with a
`since` read that found a change, a newly arrived mention included. It is null otherwise: keep the numbers you have.

### Staying current

A first page and every `since` read return a `marker`. `GET
/me/activity?since=<marker>` returns the rows that changed since then, the rows
that left (`removed`), fresh `totals` when anything changed, and a new marker.
Replace rows by `(kind, id)`. A `since` read may repeat a row that did not
change (rows changed in the 30 seconds before the marker are sent again).

`since` covers:

- every change you made: marks, a mention read on its own (it returns that
  scope's row and fresh `totals`), manual unread, state changes, and the read
  position your own post moved;
- a new preview: a top-level message in a conversation, a reply in a thread,
  or an edit of a conversation's preview;
- archiving or unarchiving a channel, hiding a DM, or bringing a hidden DM
  back (a new message, a reply included, or re-opening it): it returns fresh
  `totals`, and the conversation's row when `kinds` asks for its kind. A read
  of threads alone does not see it.
- joining or leaving a channel. Joining returns the conversation's row however
  old its last message is, and with it your thread rows in that
  channel. The join itself is not pushed: read `since` after
  it succeeds. `removed` names a conversation you left; drop its thread and
  mention rows with it (they carry `channel_id`).
- a thread your own change took off the list (a state set back to `default`
  or a flag cleared on a thread you are not otherwise part of). `removed`
  names the thread.

It returns no mention rows. A mention that arrived since the marker brings
fresh `totals` and `unread_mentions`, and nothing else: the feed is read on its
own. With `BUZZ_MENTIONABLE_GROUPS` on, so does a change to the groups you are
in that count for you: joining or leaving a group, being removed from one,
or the deletion of a group you are in. No row or `removed` entry names the
group, since the list does not show groups; only `totals` and
`unread_mentions` change.

<a id="unread-mentions"></a>
`unread_mentions` names your mentions that are unread now, so an open
[mention feed](#mentions) stays right on every page without being read again:

```json
"unread_mentions":{"ids":["<event id>", ...],"after":<unix seconds>}
```

`ids` holds at most the newest 500, newest first, and `after` says how far back
they reach. A mention you hold whose `at` is later than `after` is unread if
`ids` names it and read if not. One at or before `after` is unread if named and
otherwise unknown: leave it as it is. `after` is your account's start or
`retention_seconds` ago, whichever is later, unless the list stopped earlier,
at 500 ids or at the 2,000 newest mentions the relay examines. `ids` includes
mentions in an archived channel or a hidden DM, which the feed shows and
`totals.mention` leaves out, so do not count `ids` for a badge.
`ids` never names a mention through a group past the 128 the relay reads
([Group mentions](#group-mentions)); the feed and `totals.mention` leave it out
too. If you hold one from its live event, the rule above applies: read if its
`at` is later than `after`, otherwise leave it as it is.

A `since` read returns it whenever it returns `totals`, and whenever `kinds`
leaves out conversations or threads, whose changes such a read does not look
for. Otherwise it is null and nothing changed: keep what you have. It is also
null on a page of the list, and on a `reset`, after which an open feed is read
again from its first page. [What a client does](#what-a-client-does) says how to
apply it.

A relay from before this field leaves it out, which does not mean that nothing
changed: there, read an open feed's first page again with each `since` read
that returns `totals`.

It does not report a deletion that changes only a count, or a row whose only
change is that it aged out. `reset: true` means the marker is older than 30
days, more than 1,000 rows changed (conversations of every type if `kinds`
names any, plus threads if it names them, counted together), or the changes
would not fit in a 1 MiB response plus room for 1,000 rows' read anchors and
500 unread mentions (about 0.22 MiB more), or the relay asked every marker
issued before a change to your list to start over (a change `since` cannot
describe as rows). Discard the list and read page one; the marker that page
returns is not reset again by the same change.

`kinds` filters `rows` and the threads in `removed`. `removed` names the
conversations you left whatever `kinds` asks for, so a view of threads alone
can still drop that channel's threads. `totals` covers every kind.

A `since` read costs what the person's own list costs, not what the community
did meanwhile: it walks the person's memberships and thread rows, looks each
shared row up by its key, and then reads only the rows that changed.

The device that changes read state gets its rows in the `POST` response
below. Your other devices see the change on their next `since` read, which a
client makes on start, on reconnect, and on foreground or focus (below), or
sooner when they subscribe to the read-state signal.

### Read-state signal

Extension `buzz-v1-read-state-signal`, listed in NIP-11 `supported_extensions`
only where `buzz_v1` is served and only when the operator has turned it on
([Rollout](#read-state-signal-rollout)). After a `POST /me/read-state` in
which at least one intent changed read state (below), the relay sends one
ephemeral event, signed by the relay's own key, to every connection of that
person that asked for it, on every relay node, the writing device's included:

```json
{"kind":24260,"pubkey":"<relay>","tags":[["p","<your pubkey>"]],
 "content":"<opaque nonce>", ...}
```

A connection asks with a REQ for
`{"kinds":[24260],"#p":["<own pubkey>"],"limit":0}` after it authenticates
(NIP-42) as that pubkey. The event is never stored, so there is no history to
return; this relay runs no query for such a REQ, and `"limit":0` keeps an
earlier one from running one. A REQ for kind 24260 must name only the reader in `#p`, even
with `ids`, or the relay closes it, so no one receives another person's
signal. A REQ with no `kinds` does not receive it. Clients cannot publish
kind 24260: the relay rejects it over WebSocket and HTTP.

The signal carries no ids or state. It means "read `since` now". On connect,
send the REQ, wait for its EOSE, then read `since`, so no change falls between
the two. A device that gets a signal reads `since` as it does on foreground,
with at most one read in flight and one trailing read after it, each after a
random 0–2 second delay. A signal that arrives before a `since` read starts is
covered by that read; one that arrives while a read is in flight is covered by
the trailing read. The same read updates an open [mention feed](#mentions),
from its `unread_mentions`.

The relay waits 250 ms before it sends, and a person's writes to the same
relay process in that time share the one signal. The wait does not grow with
more writes, so a steady stream of them sends at most four signals a second
per process.

The device that wrote need not read `since` because its own signal arrived.
The `POST` response carries `signal`, the `content` of the signal its write
will send: when `rows` came back too, ignore the signal with exactly that
content. The signal can arrive before the response, so compare when the
delayed read is about to start, once your own `POST` has returned. When another
write joins the same signal, its content changes and so matches no response,
and a write that joined one gets no `signal`: read `since` for any signal you
cannot match. `signal` is also missing when nothing changed or the relay does
not send signals.

The response has no `totals` and no `unread_mentions`. So a device that shows
the mention badge or an open mention feed still reads `since`, without `kinds`,
once after its own writes settle, with or without the signal. It cannot work
either out from what it holds: a total of 99 may mean 99 or more, and two
messages can share an `at`, which is in whole seconds, while the relay compares
exact arrival times.

An intent changed read state when it moved a read position, set a state, a
follow or the unread flag, read a mention that was unread, or made mentions
unread again. An intent that is `applied` on the wire but left everything as
it was changed nothing: a repeated `mark_through` or an older one that clears
no unread flag, a `mark_read` of a mention already read, on its own or by the
read position or the account's start, or a `carry_unread` after the carryover
closed. A request in which no intent changed anything sends no signal: all of
them no-ops, `invalid` or `blocked`, or `unknown` after a timeout, which the
device's own retry or next `since` read settles. A retry of a write that had
committed before its `unknown` finds nothing left to change, so it signals no
one, and the person's other devices catch up at their next foreground read.
The wire status of an intent does not change.

A missed signal costs only the wait for the next foreground read. A message
from someone else sends no signal, since a client already receives it on its
channel subscriptions.

`buzz_read_state_signals_total` counts them by `outcome`: `sent`,
`failed` when Redis did not take it, so only connections to the sending node
got it, or `coalesced` for a write that joined a signal already waiting.

<a id="read-state-signal-rollout"></a>
#### Rollout

The signal is published on the community's global Redis topic, which every
relay node reads. A node from before this release does not know kind 24260
and has no reader check for it, so it could give the signal to a connection
that subscribed to another person's `#p`, which tells that connection who read
something and when. So a relay sends and lists the signal only when both
`BUZZ_V1_ENABLED=true` and `BUZZ_V1_READ_STATE_SIGNAL_ENABLED=true` are set,
and the second is off by default:

1. Deploy this release to every relay with the setting off. Nothing is sent
   or listed yet.
2. Set `BUZZ_V1_READ_STATE_SIGNAL_ENABLED=true` on the relays. A node
   lists `buzz-v1-read-state-signal` in `supported_extensions` once its own
   setting is on, and a client that sees it subscribes. Set without
   `BUZZ_V1_ENABLED=true`, it does nothing and the relay logs a warning at
   startup.
3. To roll back to an earlier release, unset the setting on every relay first
   and wait for the rolling restart to finish, then roll back. A signal is
   never stored, so none outlives the change.

A relay with the setting off still delivers a signal that another node sent
to its connections, through the same reader checks.

Until every relay runs this release, a node from before it also accepts kind
24260 from a client, so a person connected to such a node could send another
person's devices an extra `since` read. It carries no data. Step 1 closes it
once no earlier node is left, and a rollback to an earlier release opens it
again.

### What a client does

- **On start and on reconnect, read `since`.** Not per event, and not on a
  timer. On reconnect, first wait a random 0–10 seconds: when a relay restarts,
  every client reconnects in the same moment, and the delay spreads their
  reads. Live events still arrive during the wait.
- **When the app comes to the foreground (mobile) or its window gains focus
  (desktop), read `since`.** This is how a read on one device reaches a device
  that stayed connected: read on your phone, come back to your desktop, and it
  catches up in one small read. A window on screen that has not gained focus
  catches up only at its next focus or reconnect.
- **When `supported_extensions` lists `buzz-v1-read-state-signal`, subscribe to it** on each
  connection and read `since` when it arrives (see
  [Read-state signal](#read-state-signal)), so an open device catches up
  without waiting for focus.
- **When a `since` response has [`unread_mentions`](#unread-mentions), apply it
  to every mention you hold**, on every page of the feed you have loaded:
  - Only to mentions you held before you sent the request. One that arrived
    since may be unread and not named.
  - Mark a mention unread if it is named. Mark it read if it is not named and
    its `at` is later than `after`. Leave any other as it is. A mention you
    added from its event has no `at`: use the event's `created_at`, which is
    the author's time and so approximate.
  - Keep your own marks on top: any read or unread you have not sent, or whose
    response had not arrived when you sent the request.
  - Do not fetch a named mention you do not hold. A new one arrives as its
    event, and an older one with its page. The exception is an open feed read
    with `unread=true`, which lacks a mention that another device marked unread
    again. Read its first page again when `ids` names one you do not hold and
    either the feed's `next` is null or `ids` also names, after it, one you
    hold.
- **While connected, apply new messages to the rows yourself**, from the
  events you already receive. A message becomes its conversation's preview when
  it is top-level or a depth-1 reply broadcast to the channel, and a reply
  becomes its thread's preview; one tagged `["audience","agents"]` becomes
  neither. Either also makes that row unread, unless it is yours or the row is
  muted; the preview changes regardless. A message that tags you is a mention
  only when it earns attention.
  - For a [relayed message](#relayed-messages) of yours, leave `unread` as it
    is on every device, including the one that sent it. If you already list
    every row the message affects, skip the `since` check for this message.
    If any of them is not listed, read `since` about a second later to find
    it, unless the message is tagged `["audience","agents"]`: a thread that
    one adds to your list can wait for the next normal sync.
    An older relay may still advance your read position. The next normal
    sync picks up that change.
  - For other messages of yours, mark the row read if this client sent it.
    Otherwise leave `unread` as it is. A live post from another device read
    the row, but one the relay sent at its [scheduled](#scheduled-messages)
    time did not. Only the relay knows which, so if the row is unread, read
    `since` about a second later.
- **After joining a channel, read `since`** to get its row.
- **Keep the list and its marker across restarts**, so a start is a `since`
  read, not a first page.
- **Read the mention feed when it is opened**, and its first page again after
  a reconnect or after you join a channel: with the `since` read if it is open,
  or else when it is reopened. A first page read again replaces the rows you
  hold, except mentions that arrived after you sent the request; page on from
  its `next`. While connected, add a mention to the top from the event that
  carries it.
- **When you mark a row read, mark its mention rows read locally**: those in
  the same channel timeline, or the same thread, that arrived at or before the
  message you marked through.
- **Place the "New messages" line from the row**, and take it when the
  conversation or thread opens, before sending any mark, so it stays put for
  the visit. On an unread row: above `unread_from` when it is set; otherwise
  below `read_through.id`, before the first later message that is not yours;
  otherwise, or when the message either one names is deleted or not loaded,
  above the first message whose `created_at` is at or after `read_through.at`.
  That last one is approximate: `created_at` is the author's time. A row that
  is not unread has no line, and neither has a row flagged unread with no
  message after its anchor. Load history around the anchor to open there; the
  line does not need the whole history loaded.
- **Mute through this API.** Read `state` and always use `set_state` for
  live mutes and unmutes. Move mutes from synced preferences once, then
  stop writing them there. Send one intent per muted conversation, up to
  100 per request. Use the existing NIP-11 `supported_extensions` list.
  If it includes `buzz-v1-carry-state`, use `carry_state` for the import
  and [all its retries](#compatibility). Otherwise use the legacy
  `set_state` import. That path can overwrite a newer choice, including
  when an old replica answers discovery during a rolling upgrade.
- **Follow through this API when `supported_extensions` lists
  `buzz-v1-follow-sync`.** Without it, leave follows on NIP-RS and send no
  `set_follow`: an undated one overwrites a newer choice. With it, merge the
  relay's follows ([`GET /me/follows`](#follow-sync)) with the ones the
  client holds: per thread, the greatest `at` wins, and of two at one second
  `unfollowed` beats `auto` which beats `followed`. Then send a `set_follow`
  with its own `at` for each choice the relay lacks or has older. A follow made
  now, one made offline, a retry and the first import from NIP-RS are all that
  one step, and any order is safe.
  - Give a choice made now an `at` later than the one it replaces, even if
    that is ahead of the device's clock.
  - Leave a DM's follows and unfollows on NIP-RS, and send neither. The relay
    refuses an unfollow there, so a followed DM thread could never be
    unfollowed and would keep counting, even in a muted DM.
  - Send a choice made on this device as soon as it is saved. Compare one that
    arrives over NIP-RS from another device after the next read of
    `/me/follows`: the relay usually has it already.
  - Read `/me/follows` from the start once, then from its `next`: on
    reconnect, when a choice arrives from another device, and on focus at most
    once a minute. Read from the start again after joining a channel. Keep a
    completed `next` only once a read finishes with `more: false` and its page
    is applied. When a complete `since` read covering `thread` (`reset: false`,
    on reconnect, focus, or a read-state signal) returns `follow_changes` with
    `changed: false`, and the client holds a completed `next >= follow_changes.after`
    with no initial read, rejoin, reset, or unfinished page pending, skip
    `GET /me/follows` and advance `next` to `max(next, follow_changes.next)`.
    If `next < follow_changes.after`, read `/me/follows?after=<next>` even when
    the later window had `changed: false`.
  - Retry `unknown`. Do not retry `blocked`. An `invalid` can come from a relay
    that is not upgraded yet: keep the choice and send it in a later session,
    and never send it again without `at`.
  - Take the NIP-RS unread state ([Moving over](#moving-over-from-nip-rs))
    after the account has started. A reply that arrives between the two is
    otherwise below the account's start, and read.
  - Keep writing follows to NIP-RS while clients that read them only there
    are in use.
- **Mark read only when the person reads.** A client sends `mark_through`
  when the person opens or scrolls a conversation or thread, never as a side
  effect of following, unfollowing or moving state over.
- **Mark through the newest message the person was shown, by arrival.** Apps
  list messages in the order they were written, so the last one is not always
  the newest to arrive: an author's clock can be wrong, a message can be sent
  late, and two can share a second. A row is read once its `preview`, the newest
  to arrive, is read. When the person reaches the bottom, send `mark_through`
  for the last message there that is an anchor of that channel or thread
  ([Writes](#writes)); any other is `blocked` and reads nothing. If the person
  was also shown the `preview.id` message, send that one too, in either order:
  the position keeps the later arrival. If they were not shown it, do not send
  it. The row then stays unread, however old the message's `created_at`.

  Both marks belong to the same read of that channel or thread. The
  `preview.id` you hold can be missing before the first read or stale after
  a reconnect or deletion. Check the row returned by that read's `POST` or
  the next `since` during the same visit. If the person saw the preview
  during that read and you have not marked it, mark through it too, even
  when `unread` is false. A muted row can still have an unread mention.
  Stop checking when the person leaves the channel or thread.

  If the person marks that scope unread on this device (with or without
  a `message_id`) or a returned row shows a later rewind (`unread_from`),
  stop checking for that read immediately. Discard any unsent extra mark,
  even if queued. Recheck both conditions just before sending it. For
  a mark already sent with an unknown outcome, follow the retry order in
  [Writes](#writes).

All of this is client code. The relay serves the reads; it does not make them.
For Buzz's own clients that is buzz-app for the desktop and web app, and
buzz-mobile for the mobile app.

## Writes

`POST /buzz/v1/me/read-state` accepts 1–100 independent intents:

```json
{"intents":[
 {"type":"mark_through","target":{"channel_id":"<uuid>"},"message_id":"<64-hex>"},
 {"type":"mark_through","target":{"channel_id":"<uuid>","root_id":"<64-hex>"},"message_id":"<64-hex>"},
 {"type":"mark_read","target":{"channel_id":"<uuid>"},"message_id":"<64-hex>"},
 {"type":"mark_unread","target":{"channel_id":"<uuid>","root_id":"<64-hex>"}},
 {"type":"mark_unread","target":{"channel_id":"<uuid>"},"message_id":"<64-hex>"},
 {"type":"carry_unread","target":{"channel_id":"<uuid>"}},
 {"type":"carry_state","target":{"channel_id":"<uuid>"},"state":"muted"},
 {"type":"set_state","target":{"channel_id":"<uuid>"},"state":"muted"},
 {"type":"set_follow","target":{"channel_id":"<uuid>","root_id":"<64-hex>"},"follow":"followed","at":1731550000}
]}
```

A target without `root_id` is the channel's timeline; with it, that thread.
The two keep independent read positions.

- **`mark_through`** moves the read position forward to that message's arrival
  and clears a manual unread. It never moves back: an anchor that arrived at or
  before the current position changes only the flag. A channel anchor is a
  message of the channel's timeline (top-level, or a depth-1 broadcast reply); a
  thread anchor is the thread's root or one of its replies. A "Mark as read"
  command, which reads a row without showing it, sends its `preview.id`. A
  thread mark that reaches the broadcast reply deciding its conversation's
  unread (its preview, or the newest message from someone else behind your own
  scheduled preview) also reads the conversation (see `unread`).
- **`mark_read`** reads one message of the scope (an anchor as for
  `mark_through`) without moving the read position: a mention of you stops
  being unread on every device, and the rest of the scope stays as it was.
  This is what a client sends when a mention, or a reply that tags you, has
  been on screen long enough to count as read but the person has not reached
  the bottom. A message that does not tag you has nothing of its own to read:
  the intent is still applied, which changes nothing on screen but takes the
  next value of your change counter and, like any mark, closes the NIP-RS
  carryover (below). To read a thread's replies up to
  one the person saw, use `mark_through` on the thread: its replies are read
  in order.
- **`mark_unread`** flags the scope unread until the next `mark_through`.
  With a `message_id` it is "mark unread from here": if the read position
  had passed that message, it moves back to the instant before the message's
  arrival; the scope is flagged unread; and mentions in the scope from that
  message on that were read on their own are unread again. It only moves
  back, so it never reads a message before the one named: a position that is
  already earlier, or was never set, stays where it is. It is the one intent
  that moves a position backward. Messages from before the account started
  stay read (the floor below); only the flag shows. A position it moves back
  records the message, which rows return as `unread_from` until the position
  moves again. On a thread, moving back before the broadcast reply deciding its
  conversation's unread makes the conversation unread again.
- **`carry_unread`** is the one-time carryover from NIP-RS (below). It flags
  the scope unread, as `mark_unread` without a message does, but only until
  the person's first mark or unread is applied. After that it is applied and
  changes nothing. A `carry_state`, `set_state` or `set_follow` does not end it.
- **`carry_state`** (extension `buzz-v1-carry-state`) is the one-time
  carryover of mute state from an older client. It sets `default` or `muted`
  while `state_set_at IS NULL`. An upgraded relay stamps the scope on every
  explicit `set_state` or `set_follow`, even if the value stays the same.
  A later `carry_state` returns `applied` and changes nothing, preserving
  a recorded unmute. Older writers leave unstamped choices unprotected
  even after migration `20261219191535`. A `carry_state` never sets
  `state_set_at` or closes the NIP-RS unread carryover.
- **`set_state`** sets `default` or `muted` and records `state_set_at`. On a
  followed thread either one ends the follow.
- **`set_follow`** (extension `buzz-v1-thread-follow`) sets a thread to `followed`,
  `unfollowed` or `auto`. It is `invalid` on a channel target, and an
  `unfollowed` is `invalid` on a thread in a DM. It is `blocked` in a channel
  the person is not a member of, open ones included, because no read shows
  them its threads. `at` (extension `buzz-v1-follow-sync`) is when the person
  chose it. See [Thread follows](#thread-follows).

### Thread follows

A follow is stored in the thread's own row of `personal_read_frontiers`, in
its `state` column, so it needs no new table and no migration:

| `follow` | Stored `state` | The thread |
|---|---|---|
| `followed` | `followed` | is listed, and unread when someone else's reply arrived after your read position, with no 30-day engagement window and whether or not you ever posted in it |
| `unfollowed` | `muted` | is listed and never unread; a mention in it is still unread and counted. `invalid` on a thread in a DM: NIP-RS says an unfollow does not suppress DMs |
| `auto` | `default` | goes back to the engagement rule |

Only `set_follow` writes `followed`, and rows report it as state `default`
with `follow: "followed"`, so a client that predates follows never meets a
state it does not know. The relay names this addition `buzz-v1-thread-follow`
in NIP-11 `supported_extensions`, listed only where `/buzz/v1` is served; a
client sends `set_follow` only when it is listed.

<a id="follow-sync"></a>
#### Follow sync

Extension `buzz-v1-follow-sync`: a follow that says when the person chose it,
and a read of every choice.

**`at`** on a `set_follow` is that time, in Unix seconds, as in a NIP-RS follow
entry. The choice applies only when the thread's state on the relay was chosen
earlier, or at no recorded time; at the same second, `unfollowed` beats `auto`
and `auto` beats `followed`. This extends the NIP-RS merge rule to a total
order, so choices end the same in whatever order they arrive. An older choice
is `applied` and changes nothing. `at` more than 120 seconds ahead of the
relay's clock is `invalid`, so a wrong clock cannot hold a thread for good.
Without `at` the choice always applies: a different state is stamped at least a
second after the choice it replaces when that one is dated later, while a
repeated identical state keeps the later of `now` and the stored time so retries
do not advance ahead of the clock.

**`GET /buzz/v1/me/follows`** returns the threads the person followed,
unfollowed or reset, in the order they last changed, in channels they are a
member of. A thread with no reply, which the list leaves out, is included.

| Parameter | Meaning |
|---|---|
| `after` | The `next` of an earlier read: only what changed after it. Default 0: all of them. |
| `limit` | Threads per page, 1–500, default 100. |

```json
{"follows":[{"channel_id":"<uuid>","root_id":"<64-hex>","follow":"followed","at":1731550000}],
 "next":412,"more":false,"reset":false}
```

`next` is the position to read from: the next page while `more` is true, and
what changed since then later. A thread may be returned again unchanged,
because a mark in it moves it too. `at` is 0 when no time was recorded.
A thread muted with `set_state` is `unfollowed`, as its row is. `reset: true`
means the relay has not reached `after`, as when it was restored from a
backup: read from the start. Joining a channel does not return choices made in
it before `after`; read from the start to get them.

A `POST` that applied a `set_follow` also returns `follows`, in this shape: what
each of those threads is now, which is the newer choice when that one stood.

A complete `GET /buzz/v1/me/activity?since=<marker>` read (`reset: false`)
whose `kinds` includes `thread` also carries `follow_changes`:

```json
"follow_changes":{"after":410,"next":412,"changed":false}
```

It covers the sequence range `(after, next]` in the same counter as
`/me/follows`'s `after` and `next` (`after` is the marker's sequence, `next` is
this read's sequence). `changed` is `true` when any follow choice changed in
`(after, next]`—including resets to `auto`, mutes, and threads with no
replies—or when the person joined a channel that has follow choices since the
marker, and `false` otherwise (for example after channel reads or marks on
threads with no follow choice). It is omitted on first pages, `before` pages,
`reset: true`, and `since` reads that omit `thread`. Only skip
`GET /me/follows` when `changed` is `false` and your completed `next` (from a
`more: false` read) is at least `after`, with no initial sync, rejoin, reset,
or unfinished page pending; then advance `next` to
`max(next, follow_changes.next)`.

A follow also gives the row an engagement time of the Unix epoch when it has
none, and keeps a real one. A relay older than follows reads a thread's unread
from its engagement time alone; with none, once someone else replies, that
unread is NULL and the person's whole list fails to read. With the epoch it is
false, so on an older relay, after a rollback or during a rolling deploy, a
followed thread the person never took part in is listed and never unread, and
one they took part in reads by the engagement rule. The epoch is past every
horizon, so this relay reads it as it reads no engagement.

A follow does not move your read position. Following a thread you have never
read makes its earlier replies unread, back to the start of your account. A
client sends no `mark_through` because of a follow: a mark is for a read the
person made, and one sent with a follow can clear a manual unread they set on
another device since, carryover or not.

Two choices here are defaults that wait on product answers (Open
questions, below): that unfollowing is muting, not leaving the list; and that
`auto` exists. Following changes nothing about push.

Posting a message moves your own read position to it, in the thread and, for a
top-level or broadcast message, in the channel. No intent is needed. It does not
clear a manual unread, and while one is set, or a "mark unread from here"
moved it back, it leaves the position alone too; only `mark_through` clears it.
A retry of only the shared rows does not write it again either.

<a id="scheduled-messages"></a>
A message the relay sends for you at the time you scheduled (NIP-SL) does not
move your read position, because you may be away when it goes out. Otherwise it
is like any post of yours: it becomes the preview, makes you part of its thread
and is never unread for you. So a row whose preview is your own message can be
unread, for what others sent after `read_through`. `mark_through` with its
`preview.id` reads it as usual. Clients cannot tell it from a live post: it is
your own signed event, unchanged.

<a id="relayed-messages"></a>
A message an agent wrote and sent through your account does not move your read
position either, and otherwise acts the same way. It is a kind 9 signed by you
with exactly one `["relayed-from", "<agent pubkey>"]` tag, the key in 64
lowercase hex characters; further tag elements are ignored. The relay does not
check whose agent it is, because the tag affects only its signer's own position.

For example, someone posts a reply that [earns attention](#what-earns-attention)
after your account starts. You have never read or joined the thread. An agent
then posts your first reply through your account. The thread appears in your
list as unread because of the earlier reply. Your agent's reply is the preview.

The response is `{"outcomes":[...],"rows":[...]}`. Each intent commits on its
own and returns `applied`, `blocked` (missing or forbidden, deliberately the
same) or `invalid`, in request order. An ambiguous timeout or storage failure
returns `{"status":"unknown","retryable":true}`; retry the same operands, never
substitute a newer message. Because `mark_unread` with a message moves a
position back, a retried `mark_through` that lands after it
reads that message again: retry before sending later intents for the scope,
not after. Earlier committed outcomes survive later failures.
`rows` holds the updated conversation and thread rows of the applied targets,
in the list's row shape. A thread target whose move read or unread its
conversation's broadcast message also returns the conversation's row. A
target in a channel you have not joined, or a thread the list would not
show, has no row.
Mention rows in a marked scope are not returned: flip them locally or reload
`GET /buzz/v1/me/mentions`. A `since` read returns no mention rows, only the
updated `totals` and `unread_mentions`. `rows` is omitted when the rows could
not be read after the writes committed: the request's deadline passed, or the
read or its access recheck failed. The outcomes stand either way. `signal`, when present, is the
content of the [read-state signal](#read-state-signal) this request will send.

A read position is the relay arrival time of its anchor, never the author's
time, which the sender chooses. The order is the relay's: send the anchors the
user actually saw. `mark_through` takes the greatest; only
`mark_unread` with a message moves a position back. Arrival is the accepting
relay process's clock: it is not commit order, processes can differ by their
clock skew, and messages with the identical stamp are read together.

The relay never uses author times to guess what else the person saw. A message
that arrived after the anchor stays unread, even if it is dated earlier and sits
above the anchor in the list. A position is a single time, so a mark reads every
message that arrived up to its anchor, including a backdated one the person was
not shown.

### Push

Only a v2 lease that opts in with `skip_aware: true` can lose a wake to
`BUZZ_PUSH_SKIP_AGENTS_ONLY_ENABLED` (off by default). At match time the
relay skips messages tagged `["audience","agents"]` unless they mention
the lease author with a `p` tag or, on a lease that opted into groups
([`buzz-push-groups`](buzz-push.md#group-mentions-buzz-push-groups)), with a
`g` tag naming a group the author counts as a member of. Workflow owner
attribution does not count as a mention. An
agents-only thread title stays quiet even when it mentions the reader.
Subscriptions, including the phone's DM mute choices, still determine
which messages can match. Already queued wakes keep their delivery rules.

#### Push preview eligibility

A relay serving this API with a push descriptor and `buzz-push-lease-v2`
lists `buzz-v1-push-eligible` in NIP-11 `supported_extensions`. Check for both
extensions before opting in. After an opaque wake, fetch messages normally
and send candidate IDs to the same relay. Sign `POST /buzz/v1/push/eligible`
as [above](#discovery-and-identity), with no query string. For example:

```json
{"installation_id":"phone","event_ids":["aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"]}
```

Use the lease's `d` tag as `installation_id`. The body may contain up to
8192 bytes and must supply 1 to 64 distinct lowercase hex event IDs. A 200
response contains an ordered subset, for example `{"eligible_event_ids":[]}`.
The relay checks the signer, community, current opted-in lease generation,
unexpired wake, message visibility and current suppression rules. Only completed
wakes qualify. A batch claim can include unsent messages. A phone that
checks before completion may get no preview. A completed retry can also
reflect an ambiguous gateway response, so eligibility proves neither
acceptance nor delivery. The request shares one two-second deadline from
host policy through final authorization. Timeout returns HTTP 503.

A lease that opted into groups also counts a group mention here, as it counts
a `p` mention: it admits a listed-channel message the reader is not a member of
and exempts the message from the agents-only rule, except a thread title. The
message must be of a kind that mentions groups, sit in a channel, be written by
someone else and carry a `g` tag that names, in canonical lowercase hyphenated
form, a group the reader was in when the relay received it, and the relay's
`BUZZ_MENTIONABLE_GROUPS` switch must be on. Delivery reads the same rule. A
`g` tag for any other group counts for nothing, even when another subscription
woke the phone for the message.

A lease without `skip_aware` gets an empty result, unless it opted into
groups. Then it gets only the candidates that carry such a group mention, with
no agents-only rule applied, since the relay never skips its wakes.

Present only returned candidates that the phone has not already shown. An
empty result, a failed lookup or a missing extension after opt-in gives no
permission to preview a message. Keep excluded candidates unmarked.

#### Older phones and deploy order

Before deploying the relay, apply the nullable lease migration. Leave
`push_leases.skip_aware_generation` in place on rollback. Once SQLx records
the migration, disable startup migrations on any older binary **before**
restarting it. Set `BUZZ_AUTO_MIGRATE=false` or set `migrate.autoMigrate=false` in Helm.
Otherwise the [older migrator](database.md#5-every-schema-change-is-backward-compatible-with-the-running-app)
fails at startup with `VersionMissing`, even after all v2 leases expire.

A renewal by an older relay changes the generation, so the previous
opt-in no longer applies. Keep `BUZZ_PUSH_LEASE_V2_ADVERTISED` off until every
node behind the origin accepts v2 leases. The `buzz-push-lease-v2`
extension signals lease support alone. Before opting in, clients that
need signed preview lookups must also check for `buzz-v1-push-eligible`.
When deploying the preview API, keep advertisement off until every node
can also serve signed `POST /buzz/v1/push/eligible` requests. On rollback,
stop advertising first and keep serving lookups until existing leases expire.

## Moving over from NIP-RS

The relay cannot read NIP-RS: its blobs are encrypted to their owner. Every
read position is floored at the moment the account starts, so on its own the
switch would make everything that was unread under NIP-RS read.

The client carries that unread state over once, with `carry_unread`:

1. When a client first uses v1 for an account, it takes every channel and
   thread it shows as unread under NIP-RS, manual unread overrides included,
   and sends one `carry_unread` for each, 100 to a request. That is only what
   the person sees as unread: the channels, and the threads the client lists.
   NIP-RS counts a context with no stored state as unread; never carry one
   that is unread only for that reason. It retries a request until every
   outcome is known.
2. Each flags its scope unread on the relay. The row stays unread until the
   person reads it with `mark_through`, on any device. A flag also keeps a
   thread on the list after the 30-day window, which is why only threads the
   client already lists are carried.
3. The person's first applied mark or unread (any intent but `carry_unread`,
   `carry_state`, `set_state` and `set_follow`) closes the carryover for the
   account. A `carry_state`, `set_state` or `set_follow` leaves it open, so
   moving mutes over first is safe, and so would be a follow: a carried flag on
   a muted scope shows only once it is unmuted. From then on `carry_unread`
   is applied and changes nothing, so a retry that lands late, or a second
   device that upgrades later, cannot undo what the person did since.
   Accounts that already exist when migration 0123 applies start with the
   carryover open, whatever they sent before it. The client sends the
   carryover once per account.
4. So from its first v1 start the client holds every intent other than
   `carry_unread`, automatic ones included: the `mark_through` it sends when a
   conversation opens or scrolls, and a dwell `mark_read`. It holds them
   until both:
   - its NIP-RS state is loaded and decrypted, or confirmed absent (a fetch
     that failed, or timed out, is not absent: keep holding and retry); and
   - every `carry_unread` request has returned a known outcome for every
     intent in it.

   It never puts another intent ahead of a `carry_unread` in the same
   request: intents apply in request order, and the first mark closes the
   carryover for the rest.

What does not carry over, by design: the old unread mention counts, where
the "new messages" line sat (a carried scope's `read_through` is the
account's start with no id, or the person's own later post), and reads made
on a device that has not upgraded yet, which reach the relay only once that
device upgrades. The counts and the line come back with the next new
message. A carryover cut short by another device's intent leaves the scopes
it had not reached read. A "mark unread" made on a device that has not
upgraded yet, after another device has upgraded, does not carry over once
the person has marked or flagged unread on the upgraded device: the
carryover is closed by the time the older device upgrades and sends it.

When you post, your read position now moves to your message
([Writes](#writes)), so earlier unread messages in that channel timeline or
thread are read. NIP-RS left them unread. A message the relay sends at its
[scheduled](#scheduled-messages) time does not move it, nor does a
[relayed](#relayed-messages) one.

Only the guard is relay code, in this repository. Reading the NIP-RS state and
sending the `carry_unread` intents is client code: in buzz-app for the desktop
and web app, and in buzz-mobile for the mobile app. Both hold and decrypt
their own NIP-RS state today.

Mentions and replies read by dwell, and messages marked unread one by one,
were kept on one device under NIP-RS. From the switch on they are kept on the
relay and agree on every device.

## Stored state

| Table | One row per | Holds |
|---|---|---|
| `channel_heads` | conversation | newest top-level message with its arrival, text and latest edit; which message is the newest by anyone other than its author |
| `thread_heads` | thread with a reply | newest reply with its arrival and text; which reply is the newest by anyone other than its author |
| `personal_read_frontiers` | person and scope | read position and the message it was read through, the message "mark unread from here" named, state and when it was last explicitly set (`state_set_at`), manual unread, when the person was last part of the thread, their change counter at their last write |
| `personal_read_accounts` | person | when unread tracking started, their change counter, the counter value below which markers must reset, when the NIP-RS carryover closed |
| `event_mentions` | person tagged in an event | now also the event's arrival and thread root, and when the person read it on its own (`read_at`) |
| `group_mention_reads` | person and group-tagged message they read on their own | the message's arrival, channel and thread root, and when they read it (`read_at`). A mention of a group is never stored per member: this row exists only once the person reads that message by itself |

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

A row's newest message decides unread for everyone but its author. For the
author, the newest by anyone else decides it. Each row keeps both, so a read
does not search the log for unread messages.

- **On a message.** The storing transaction only records in memory what it
  stored. After it commits, a background writer in the same process coalesces
  per channel and writes the shared rows about 25 ms later, in its own
  transactions of 64 channels each. A busy channel costs one write per interval per relay process,
  and no message transaction holds or waits for a shared row. The same write
  moves the author's read position (not for a
  [scheduled](#scheduled-messages) or [relayed](#relayed-messages) message)
  and, for a reply that earns attention, marks the thread as one the parent's
  author, the people tagged, and (in a DM) every current member are part of.
  Only a relay with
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
  account's start, which is all a rebuild could add. The check for rows
  behind the log is best effort too: when one of its two queries (channels,
  then threads) passes its 3-second statement timeout, loses a lock wait or
  deadlocks, the read serves the rows as stored rather than failing, and the
  next read checks again. Any other error, including no connection in time,
  still fails the read. Either way, the channels the check found before it
  stopped are rebuilt. A stored row whose message or latest edit has been
  deleted then shows no preview, so a deleted text is never returned
  (`Db::start_and_repair` and `conversations_sql` in
  `crates/buzz-db/src/store/activity/read.rs`).
- **On an intent.** The person's account row is locked and its counter
  incremented; the scope's row is stamped with it. Counter order is therefore
  commit order, which is what makes the personal half of `since` exact.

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

`buzz_db_activity_carry_unread_after_close_total` counts `carry_unread` intents
applied after the person's carryover closed, which change nothing (Moving over
from NIP-RS). During the controlled rollout it shows whether clients let
other intents ahead of the carryover; a late retry or a second device adds a
few.

`buzz_db_activity_repairs_skipped_total` and
`buzz_db_activity_repairs_unfinished_total` count reads that could not get a
turn to rebuild, or ran out of time; both are expected while a deployment's
rows are first being built. `buzz_db_activity_freshness_check_seconds` times
the check that comes before the rebuild, labelled `outcome`: `checked`,
`timed_out`, `busy` or `error`. A read whose check timed out or was busy
served its rows as stored, so those should stay rare; one with `error`
failed.

### Limits

These are accepted. Each is rare, and the counters above watch the first two.

- **A lost write of a person's own row is not repaired.** People's own rows
  are written separately from the shared rows and before them, and nothing
  rebuilds them. If that write is lost (the process was killed before it ran,
  or eight attempts failed), the author may see earlier messages as unread,
  and a person replied to, tagged in it, or in its DM is not added to its
  thread: the thread is missing from their list until its next reply. The mention row is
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
- Threads you neither followed, muted nor flagged leave the list 30 days
  after you were last part of them.
- A follow on a thread with no reply yet is returned by `/me/follows` only:
  the list shows a thread once it has a reply.
- A relay from before `buzz-v1-follow-sync` answers a `set_follow` with `at` as
  `invalid` and has no `/me/follows`, so both can fail while a rolling upgrade
  is under way.
- Mention rows written before this migration have no arrival time and are not
  listed or counted until the backfill below fills them, for the last 30 days.
- The unread mention total, and each page of the mention feed, examines at
  most 2,000 of the person's mentions, including ones for agents only, which
  are then left out.
- A thread a person was already listed in because a reply for agents only
  tagged or answered them stays listed until its 30 days pass, or the
  operator backfill rebuilds the person's rows; the rule applies to new
  writes.
- A DM thread whose replies that earn attention arrived before DM members
  were added on write, and that you never posted in, were replied to in, or
  were tagged in, stays off your list until its next reply that earns
  attention.
- A read looks for a missing thread row in every thread on the person's
  list, but checks only 512 threads for a stale one: those the person
  follows, then the most recently engaged. For a person on more, a thread
  past those whose row is
  stale (its write was lost, the row exists) stays stale until its next
  write, or a read that names it. A thread on the list only because it is
  muted or flagged unread has no recent engagement time and is checked last. This is the same loss as the lost-write
  limits above.
- The rebuild examines a conversation's newest 512 events and a thread's newest
  512 replies. A conversation whose newest 512 events hold no top-level message
  (a channel where everything since is reactions, edits or thread replies)
  shows no preview until a new one arrives. A thread whose newest 512 replies
  are all for agents only is left off the list, as a thread with no reply is,
  until a reply that earns attention arrives.
- A thread row written before replies for agents only stopped moving it keeps
  such a reply as its preview and arrival until the thread's next reply that
  earns attention, or until the row is rebuilt.
- A row can be unread for a moment after you post in it. Your read position is
  written about 25 ms after the post, or later if that write is retried, and a
  read that rebuilds the row before then still counts the earlier messages. The
  next read is right. If the write lands more than 30 seconds late, a `since`
  read can miss it, and an open mention feed shows those mentions unread until
  something else changes or it is next read.
- Rows from before migration 20261219233015 do not have the newest message by
  someone other than the head's author, and a relay from before it does not
  update it. Where it is missing, the row is read for the head's author, as
  before, until someone else posts there.
- The operator backfill (Rollout) cannot tell a scheduled reply from a live
  one, and does not look for [relayed](#relayed-messages) ones, so it moves
  the author's read position to both.
- A `since` read walks all of the person's thread rows, live or not. They
  grow with every thread a person has ever been part of.
- At most 64 people tagged by one message (extra tags are dropped silently),
  and 1,024 `(person, thread)` pairs per channel per write interval (and at
  most 1,024 DM `(member, thread)` pairs per channel per write interval,
  ordered by thread root then member), are marked part of a thread;
  `buzz_db_activity_people_writes_dropped_total` counts each staged pair
  dropped above the channel cap and increments once per committed DM write
  whose member expansion truncates.
- A thread stops being unread 30 days after you were last part of
  it, without a `since` change.
- 64 KiB write body; 1 MiB response, plus room for 1,000 rows' read
  anchors and 500 unread mentions (about 0.22 MiB) on a `since` read. DB
  statement and lock deadlines and an eight-second request deadline bound the
  work.

Apply every migration this build ships (or the equivalent desired schema),
including 20261209170110, 20261219191535 and 20261219233015. They include
search's 0125 and 0126, described in [the search deployment guide](opensearch-search-deployment.md). 0123 adds two nullable columns,
`event_mentions.read_at` and `personal_read_accounts.carry_closed_at`, with no
default and no index. 0118 creates `channel_heads` and `thread_heads` empty,
adds nullable or defaulted columns to the three existing tables and makes
`personal_read_frontiers.through_timestamp` nullable. The two shared tables
have no index beyond their primary key: every read reaches them by key from
the person's own rows. 0119 builds the one new index, on `event_mentions` by
person and arrival, inline and verifies it. 0124 does the same for a partial
index on the mentions read on their own, which "mark unread from here" scans;
it holds only rows with `read_at` set, so it starts empty and ingest never
writes it. 20261209170110 adds two nullable columns,
`personal_read_frontiers.unread_from_message_id` and `unread_from_at`, with no
default, no CHECK and no index; only "mark unread from here" writes them, with
the position it moved back to. A relay built before 20261209170110 never reads
or writes them. A read returns the message only while the position is still
that one, so a value left behind once a relay of either build moves the
position is never returned. 20261219191535 adds one nullable column,
`personal_read_frontiers.state_set_at`, with no default, no CHECK and no index;
only `set_state` and `set_follow` write it, and `carry_state` skips any row
where it is set. A relay built before 20261219191535 leaves the column
untouched, even during a rolling upgrade or after a rollback. If the column
is null, a choice written by that relay remains open to a late `carry_state`.
20261219233015 adds the nullable columns `other_id`, `other_created_at` and
`other_received_at` to `channel_heads` and `thread_heads`, with no default, no
CHECK and no index. A relay built before it never reads or writes them, and no
existing row is filled in.
0119's inline build is bounded; on a large `event_mentions` build the index
first (Rollout, step 0). The previous release never reads or writes the new columns, and its
inserts keep working against the migrated schema.

### Rollout

Relays write these rows only while `BUZZ_V1_ENABLED=true`. History stored
before that is filled once, by an operator, after every relay runs with it on:
both when the release arrives with the API on, and when the API is turned on
later, for the messages stored while it was off. Run the backfill (step 1)
before any client uses the API, or skip it. Run later, it can undo a person's
move of their read position, and it stamps all of a person's threads in one
window with the same position, so a page of `/me/follows` that ends among them
skips the rest.

0. **Large deployments, before the migrations.** `event_mentions` is large.
   Apply 0118, build the index with `CREATE INDEX CONCURRENTLY` (the
   statement is in 0119's header), then apply 0119, which verifies it and
   skips an index that already exists. Do the same for 0124: apply 0123,
   build its index concurrently (the statement is in 0124's header), then
   apply 0124.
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

## Compatibility

Clients must ignore unknown response fields and unknown row kinds. Requests
are strict: unknown parameters and intent types are rejected, so send a new
one only when the relay lists its name in NIP-11 `supported_extensions`, and
ignore names you do not know. A name is `buzz-v1-<name>` and is listed only
where `buzz_v1` itself is served. A relay that lacks a name does not have the
addition, so a client that does not know one keeps using version 2 as it is.
A new WebSocket event gets a name in `supported_extensions` and its own section
here, which defines how a connection opts in: the
[read-state signal](#read-state-signal) reaches only the person's own
connections, through a REQ that names their pubkey in `#p`.

The relay keeps `version` at 2 and keeps every version-2 request and response
working. A new request parameter, intent type or WebSocket frame gets a name
in `supported_extensions`, its section here, and code that serves it. A new
response field or row kind needs no name, since clients ignore what they don't
know. No addition changes what a version-2 request does. A change that cannot
keep version 2 working is not made under this path: it needs a new base path,
served alongside this one until clients that know only version 2 are gone.
Phone builds stay installed for weeks, so a relay that blanked them for a new
version would break read state for everyone who has not updated.

Version 2 includes the intents `mark_read`, `mark_unread` with a
`message_id`, and `carry_unread`. For a [mute import](#what-a-client-does),
choose the intent before the first write. During a rolling upgrade, one
replica can advertise `buzz-v1-carry-state` and another can reject
`carry_state` as `invalid`. Keep that import pending. If later discovery omits
the extension, wait until it returns. Retry only as `carry_state`. Retrying as
`set_state` could undo an unmute made between the two requests.
Rows carry `read_through` and `unread_from`
from relays with migration 20261209170110; the version is unchanged, so a client looks
for the keys, and a row without them leaves the line to the client.

Not in this version: a window of rows around a given message, search cursors,
reading NIP-RS on the relay, per-row mention counts, reply counts, and a
server-side unread filter for
conversations and threads (the client holds that whole list and filters it).
Each was left out because no view draws it yet; add it when one does.

## Open questions

- **Older clients.** How long must a mute set through this API also be written
  to the place older clients read it from?
- **Unfollow.** Is unfollowing a thread the same as muting it (built: never
  unread, a mention still gets through, still listed), or should it leave the
  list? Leaving the list would store a new value and filter it in the list
  query.
- **`auto`.** Should a client be able to hand a thread back to the engagement
  rule (built), or is it only follow and unfollow? Without it, `auto` is
  removed from the intent.
- **Which writes signal.** A request signals when it changed read state
  (built), including mutes, follows and the carryover, since they share one
  write path. Should only read and unread changes signal?
- **Others' messages.** Should a new message from someone else that changes
  your totals also signal (built: no, your channel subscriptions already carry
  it)?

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
scrubs, and as its last step any preview that still names the person, such as
one a write in flight brought back. Community erasure
inventories these tables, `channel_heads` and `thread_heads` included. They
are written only through the relay's community-admitted transactions and carry
no write-fence trigger. There
is no new public account export/reset endpoint. Operator-assisted erasure/export
must use the established authenticated operational process and explicitly scope
both community and actor; never equate the read-time horizon with data erasure.

There is no down migration, and disabling the API is not a rollback. A relay
built before 0118 that restarts with `BUZZ_AUTO_MIGRATE=true` (the Helm default)
refuses to start on the migrated schema. Whole-community deletion run from a
build older than #9815 rejects the two new tables.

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
authors may see earlier messages as unread, and threads they pulled people into
are missing from those people's lists until their next reply (Limits). v1
clients lose access to read state and keep their unsent intents until it
returns. Neither setting changes NIP-RS state or how NIP-RS requests are
processed. While enabled, v1 requests count against the signer's existing
API-call quota and share the existing writer database pool with other relay
work.

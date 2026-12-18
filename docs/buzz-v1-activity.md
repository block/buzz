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
NIP-11 `supported_extensions` (see [Compatibility](#compatibility)), today
[`buzz-v1-thread-follow`](#thread-follows), wherever `/buzz/v1` is served, and
[`buzz-v1-read-state-signal`](#read-state-signal), once the operator has turned
it on ([Rollout](#read-state-signal-rollout)). Version 1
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
 "next":"<cursor>|null","marker":"<opaque>|null","reset":false}
```

### Rows

| `kind` | `id` | Listed when | `preview` |
|---|---|---|---|
| `channel`, `dm`, `solo` | channel UUID | you are a current member of the channel. `dm` is a DM channel, `solo` a channel labelled `buzz.solo`, `channel` the rest | newest top-level message |
| `thread` | root event id | the thread has a reply, its channel is one you are in, and you are part of it: you replied, or a reply that [earns attention](#what-earns-attention) answered your message or tagged you, within the last 30 days; or you followed it, muted it or flagged it unread | newest reply |
| `mention` | the mentioning event id | a message of an eligible kind in a channel you are in tags you with `p`, arrived within `retention_seconds`, is not deleted, is not yours and [earns attention](#what-earns-attention) | the message itself |

`root_id` is present on thread rows and on mentions inside a thread. Names,
types, membership lists and archived state come from Nostr channel metadata,
not this API.

- **`preview`** is what to show. For a conversation it follows the channel
  window's rule: a message with no parent, or a depth-1 reply broadcast to the
  channel. A message tagged `["audience","agents"]` is never a conversation's
  preview; a thread's preview is its newest reply, whatever its audience. The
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
  - conversation: its preview is someone else's and arrived after your read
    position, or you flagged it unread. A reply that is not broadcast never
    makes a conversation unread.
  - thread: its newest reply is someone else's and arrived after your read
    position, and you were last part of it (posted, were replied to, were
    tagged, by a reply that [earns attention](#what-earns-attention)) within
    30 days, or you follow it, however long ago that was. Or you flagged it
    unread.
  - mention: it arrived after the read position of the channel timeline or
    thread it is in, and was not read on its own (`mark_read`). Marking that
    scope read reads its mentions.
  - A `muted` conversation or thread is never unread. A mention row inside it
    is still unread and still counted: a mention gets through a mute.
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
earns none is stored, delivered and shown like any other, and a thread's row
still moves to it and previews it. It never makes a conversation unread, is
never a mention row or counted in `totals.mention`, and does not bring back a
hidden DM (NIP-DV). That holds even when it tags you: agents use this tag
exactly when people need not look. Any other `audience` value, or none, is for
everyone. A reply for agents only does not make anyone but its author part of
its thread: tagging you, or answering your message, puts no thread on your
list.

The relay decides this in one place (`buzz_core::attention::earns_attention`,
with its SQL twin in `crates/buzz-db/src/store/activity/attention.rs`), so
the conversation preview, mentions, thread membership and DM resurfacing
cannot disagree, and a later signal is added there. A client applying live
events to its rows uses the same rule (below). A thread's unread and push do
not use it yet: a thread you are part of still goes unread on a reply for
agents only, and push still wakes for one unless the relay skips them (see
[Push](#push)).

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
which the client that did it knows and other devices learn from their next
`since` read, or from the [read-state signal](#read-state-signal). To refresh
the feed, read its first page again.

A page examines at most 2,000 of the person's mentions. With `unread=true`, or
when many of them cannot be shown (deleted, or in a channel the person left),
a page can come back short, or empty, with a `next`: follow it. `next` is null
only at the end of the feed.

### Totals

`totals` is the number of unread rows of each kind over the whole set,
whatever the filter and page. `totals.mention` is your unread mentions, and
stops at 99. It comes with a first page of the list (no `before`) and with a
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
- joining or leaving a channel. Joining returns the conversation's row however
  old its last message is, and with it your thread rows in that
  channel. The join itself is not pushed: read `since` after
  it succeeds. `removed` names a conversation you left; drop its thread and
  mention rows with it (they carry `channel_id`).
- a thread your own change took off the list (a state set back to `default`
  or a flag cleared on a thread you are not otherwise part of). `removed`
  names the thread.

It returns no mention rows. A mention that arrived since the marker brings
fresh `totals`, and nothing else: the feed is read on its own.

It does not report a deletion that changes only a count, or a row whose only
change is that it aged out. `reset: true` means the marker is older than 30
days, more than 1,000 rows changed (conversations of every type if `kinds`
names any, plus threads if it names them, counted together), or the changes
would not fit in a 1 MiB response plus room for 1,000 rows' read anchors
(about 0.19 MiB more): discard the list and read page one.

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
(NIP-42) as that pubkey. Keep `"limit":0`: the event is never stored, so there
is no history to return, and without it every connect and reconnect runs a
history query over the event store for nothing, whose failure closes the live
subscription. A REQ that can match kind
24260 must name only the reader in `#p`, even with `ids`, or the relay closes
it, so no one receives another person's signal. A live REQ with no `kinds`
and `#p` naming only the reader matches it too, as it matches every
reader-only kind: a client ignores kinds it does not know. Clients cannot publish kind 24260: the relay
rejects it over WebSocket and HTTP. The event is never stored.

The signal carries no ids or state. It means "read `since` now". A device
that gets it reads `since` as it does on foreground, with at most one read in
flight and one trailing read after it, each after a random 0–2 second delay.
A signal that arrives while a read is in flight, one the device started for
its own write included, is covered by that trailing read. A signal that
arrives before a `since` read starts is covered by that read, so a device
that reads `since` after its own `POST` needs no second read for a signal of
its own that has already arrived; one that arrives during the read costs the
one trailing read. A device cannot tell its own signal from another device's,
so it does not skip one because it just wrote: its own `POST` returns only
its own write, and another device's write a moment later is known only from a
signal that arrives after its read started. A device with the
[mention feed](#mentions) open also reads that
feed's first page again, with the same `unread` filter, in the same
coalesced read: `since` returns `totals.mention` but not which mention
changed, and a count that stops at 99 can stay the same while the feed
changes, so compare rows, not totals. One
request sends one signal however many intents changed something. An intent
changed read state when it moved a read position, set a state, a follow or
the unread flag, read a mention that was unread, or made mentions unread again. An intent
that is `applied` on the wire but left everything as it was changed nothing:
a repeated `mark_through` or an older one that clears no unread flag, a
`mark_read` of a mention already read, on its own or by the read position or
the account's start, or a `carry_unread` after the carryover closed. A
request in which no intent changed anything sends no signal: all of them
no-ops, `invalid` or `blocked`, or `unknown` after a timeout, which the
device's own retry or next `since` read settles. A retry of a write that had committed before its `unknown`
finds nothing left to change, so it signals no one, and the person's other
devices catch up at their next foreground read. The wire status of an intent does not change, and a client
cannot tell which intents changed something. A missed signal
costs only the next foreground read. A message from someone else sends no
signal, since a client already receives it on its channel subscriptions.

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
   setting is on, and a client that sees it subscribes.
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
  without waiting for focus. If the mention feed is open, read its first page
  again in the same coalesced read.
- **While connected, apply new messages to the rows yourself**, from the
  events you already receive. A message becomes its conversation's preview and
  makes the row unread when it is top-level or a reply broadcast to the
  channel, is not yours, is not tagged `["audience","agents"]`, and the
  conversation is not muted. A reply that is not yours does the same for its
  thread's row, whatever its audience. A message that tags you is a mention
  only when it earns attention.
- **After joining a channel, read `since`** to get its row.
- **Keep the list and its marker across restarts**, so a start is a `since`
  read, not a first page.
- **Read the mention feed when it is opened**, and its first page again when
  it is reopened after a reconnect. While connected, add a mention to the top
  from the event that carries it.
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
- **Mute through this API.** `state` is where a mute is read and `set_state`
  where it is written, on every device. A client that still keeps mutes in its
  own synced preferences moves them here once: one `set_state` per muted
  conversation (100 per request), then stops writing them there.
- **Leave follows on NIP-RS for now.** A client keeps reading and writing a
  person's follows in its own synced follows, as before, and sends no
  `set_follow` yet, not even for a follow or unfollow the person makes now.
  Telling the relay about follows, the person's live changes and their
  existing follows alike, is one later step (follow-up 10430-6). Until then
  the relay holds no follows, and lists a thread by engagement, a mute or an
  unread flag, as before. Two things are missing first:
  - **A read of a follow by thread root** (follow-up 10430-5). The list shows
    a thread only once it has a reply, so a follow on a message with no reply
    yet cannot be read back from the relay (see [Limits](#limits)).
  - **Writes that cannot overwrite a newer choice** (follow-up 10430-6): a
    `set_follow` applied only while the thread's state on the relay is still
    what the client last saw, retries included. NIP-RS keeps the newest
    choice by when the person made it; the relay keeps whichever write
    arrived last.

  Sending follows before then would race in four ways:
  - A delayed or retried `set_follow`, live or imported, would re-follow a
    thread the person had since unfollowed on another device, because a
    write replaces the stored state, and its replies would count as unread
    again.
  - On first use, a reply that arrived after the client took its NIP-RS
    state but before the account started would already be below the
    account's start, so an import could not keep it unread.
  - A `mark_through` sent to restore what NIP-RS showed as read would clear
    a manual unread the person had since set on another device, even when
    the read position did not move.
  - A `mark_through` sent along with a follow would do the same, even after
    the carryover has closed.
- **Mark read only when the person reads.** A client sends `mark_through`
  when the person opens or scrolls a conversation or thread, never as a side
  effect of following, unfollowing or moving state over.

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
 {"type":"set_state","target":{"channel_id":"<uuid>"},"state":"muted"},
 {"type":"set_follow","target":{"channel_id":"<uuid>","root_id":"<64-hex>"},"follow":"followed"}
]}
```

A target without `root_id` is the channel's timeline; with it, that thread.
The two keep independent read positions.

- **`mark_through`** moves the read position forward to that message's arrival
  and clears a manual unread. It never moves back: an anchor that arrived at or
  before the current position changes only the flag. A channel anchor is a
  message of the channel's timeline (top-level, or a broadcast reply); a thread
  anchor is the thread's root or one of its replies. To mark a row read, send
  its `preview.id`.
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
  moves again.
- **`carry_unread`** is the one-time carryover from NIP-RS (below). It flags
  the scope unread, as `mark_unread` without a message does, but only until
  the person's first mark or unread is applied. After that it is applied and
  changes nothing. A `set_state` or `set_follow` does not end it.
- **`set_state`** sets `default` or `muted`. On a followed thread either one
  ends the follow.
- **`set_follow`** (extension `buzz-v1-thread-follow`) sets a thread to `followed`,
  `unfollowed` or `auto`. It is `invalid` on a channel target, and an
  `unfollowed` is `invalid` on a thread in a DM. See
  [Thread follows](#thread-follows).

### Thread follows

A follow is stored in the thread's own row of `personal_read_frontiers`, in
its `state` column, so it needs no new table and no migration:

| `follow` | Stored `state` | The thread |
|---|---|---|
| `followed` | `followed` | is listed, and unread when its newest reply is someone else's and after your read position, with no 30-day engagement window and whether or not you ever posted in it |
| `unfollowed` | `muted` | is listed and never unread; a mention in it is still unread and counted. `invalid` on a thread in a DM: NIP-RS says an unfollow does not suppress DMs |
| `auto` | `default` | goes back to the engagement rule |

Only `set_follow` writes `followed`, and rows report it as state `default`
with `follow: "followed"`, so a client that predates follows never meets a
state it does not know. The relay names this addition `buzz-v1-thread-follow`
in NIP-11 `supported_extensions`, listed only where `/buzz/v1` is served; a
client sends `set_follow` only when it is listed. Clients send none yet:
follows stay on NIP-RS until follow-ups 10430-5 and 10430-6 land
([What a client does](#what-a-client-does)).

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
`auto` exists. Following adds no push (see [Push](#push)).

Posting a message moves your own read position to it, in the thread and, for a
top-level or broadcast message, in the channel. No intent is needed. It does not
clear a manual unread, and while one is set, or a "mark unread from here"
moved it back, it leaves the position alone too; only `mark_through` clears it.
A retry of only the shared rows does not write it again either.

The response is `{"outcomes":[...],"rows":[...]}`. Each intent commits on its
own and returns `applied`, `blocked` (missing or forbidden, deliberately the
same) or `invalid`, in request order. An ambiguous timeout or storage failure
returns `{"status":"unknown","retryable":true}`; retry the same operands, never
substitute a newer message. Because `mark_unread` with a message moves a
position back, a retried `mark_through` that lands after it
reads that message again: retry before sending later intents for the scope,
not after. Earlier committed outcomes survive later failures.
`rows` holds the updated conversation and thread rows of the applied targets,
in the list's row shape; a target in a channel you have not joined, or a thread
the list would not show, has no row.
Mention rows in a marked scope are not returned: flip them locally or reload
`GET /buzz/v1/me/mentions`. A `since` read returns no mention rows, only the
updated `totals`. `rows` is omitted when the rows could not be read after the
writes committed: the request's deadline passed, or the read or its access
recheck failed. The outcomes stand either way.

A read position is the relay arrival time of its anchor, never the author's
time, which the sender chooses. The order is the relay's: send the anchors the
user actually saw. `mark_through` takes the greatest; only
`mark_unread` with a message moves a position back. Arrival is the accepting
relay process's clock: it is not commit order, processes can differ by their
clock skew, and messages with the identical stamp are read together.

### Push

A phone's push lease (NIP-PL) says what may wake it. Two relay settings, both
off by default, hold back more. Both apply after a lease's filters match, from
the lease author's own state, and never widen what a filter matches. Both
apply only to a lease that says it can take them (see [Older
phones](#older-phones-and-deploy-order)); every other lease wakes as if both
were off. A message
that tags the lease's author with `p` (in any letter case, as the mention feed
counts it) always gets through both, except an agents-only thread title.

With `BUZZ_PUSH_V1_MUTES_ENABLED=true` the relay skips a message where every
scope it sits in is quiet for the lease's author through this API. It checks
when it queues a wake and again just before it sends one, so a mute set in
between still holds it back. The check before sending reads the message first,
so a message that tags the person goes out without reading their mutes:

| The message | Skipped when |
|---|---|
| top-level, in a conversation | the conversation is `muted` |
| a reply | its thread is `muted` or unfollowed, or the conversation is `muted` and the thread is not awake for them |
| a reply broadcast to the channel | the conversation is `muted` and the thread is not awake for them |

A thread is awake in a muted conversation if they follow it or were part of it
within the last 30 days, by the list's own rule: they replied, or a reply that
[earns attention](#what-earns-attention) answered their message or tagged
them. A reply that answers them counts at once. Their own reply counts once
the relay has recorded it, a moment after it is stored, so another reply in
that moment can still go quiet. Following adds nothing a lease would not
already wake. Messages outside a channel are unchanged. The match worker
queues older phones’ wakes and mentions before checking mutes. It allows
250 ms total for batches of up to 256 reader and event pairs, including
connection acquisition and one retry per failed batch. If the lookup fails or times out,
it queues unresolved wakes for the send-time mute check. When a message
has both groups, the first successful write records which installation
generations still need a wake. A retry can only enqueue those targets.

Each delivery batch of up to 16 wakes shares 250 ms of mute lookup time.
Both workers limit PostgreSQL statement time as well as client wait time.
The relay checks access after the optional lookup, including on timeout.
It locks the wake and checks access, event, lease and claim again before
recording dispatch in the same transaction as the serving lease. It commits
before contacting the gateway.

Temporary access errors defer delivery until recovery or wake expiry.
Eight expired worker claims retire a wake. Only retryable gateway failures
spend the transport retry budget. Dispatch increments the attempt count
that older workers use to recognize a possible replay after a lost
acknowledgement. A terminal replay retires the wake without proving provider
acceptance.
A queued wake is tied to its lease generation. Renewal invalidates a wake
that has not yet been sent.

A DM is a conversation here like any other, so a muted DM is quiet for push.
A DM message that tags the person still wakes them, by the rule above. Desktop
tags only an agent partner, and current phones tag a person in a one-to-one
DM only when the sender's phone does not yet know whether they are an agent,
but older phone builds tag every DM partner on each message. A muted DM from such
a phone still wakes the person: a known limit, since the relay cannot tell
that tag from a typed mention.

Push and the list differ here on purpose:

- A conversation mute reaches its threads for push. In the list it does not.
- A broadcast reply in an unmuted conversation still wakes the person though
  its thread is muted, because it also sits in the conversation's timeline.
- A tagged agents-only message wakes the person it tags. In the list it stays
  quiet.

The setting takes effect only while `BUZZ_V1_ENABLED` is on as well: the
took-part times come from the activity writer, which runs only then. Turn it
on only after every relay node runs with `BUZZ_V1_ENABLED` and the activity
backfill has finished, once phones keep their mutes and follows here. On a
rollback, turn it off before turning `BUZZ_V1_ENABLED` off.

With `BUZZ_PUSH_SKIP_AGENTS_ONLY_ENABLED=true` the relay skips an agents-only
message (`["audience","agents"]`) for every lease except those of the people it
tags. An agents-only thread title (NIP-TT) stays quiet even for the people it
tags, as NIP-TT says it never notifies.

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
unexpired wake, message visibility and current suppression rules. It accepts
delivered wakes and live sending claims because a device can receive a wake
before the gateway acknowledges it. A worker can claim a batch before it
sends any of its wakes. A completed retry can also reflect an ambiguous
gateway response. Eligibility proves neither acceptance nor delivery and
cannot identify which wake arrived. This read never changes activity or
read state.

Present only returned candidates that the phone has not already shown. An
empty result, a failed lookup or a missing extension after opt-in gives no
permission to preview a message. Keep excluded candidates unmarked.

#### Older phones and deploy order

Both settings apply only to a NIP-PL v2 lease that carries `skip_aware: true`,
when the relay matches and again when it sends. A phone sets it only if
it checks [preview eligibility](#push-preview-eligibility) before displaying
a message. A wake carries no event id (NIP-PL), and a
phone that answers one by showing the newest message its lease matches can show
a newer skipped message and never show the one that woke it. A v1 lease, as
every older phone sends, gets every push it got before, with either setting on.
v1 is unchanged: a v1 lease that carries `skip_aware` is rejected as an unknown
field, as before.

A relay built before v2 rejects a v2 lease (`unsupported version`, or `unknown
field` for `skip_aware`), and that phone would then get no pushes from it. So
the relay lists `buzz-push-lease-v2` in NIP-11 `supported_extensions`, beside
`buzz-push-v1`, only while `BUZZ_PUSH_LEASE_V2_ADVERTISED=true`, which is off by
default. A phone sends v2 only to a relay that lists it. Turn the setting on
only once every node behind the origin accepts v2 and serves the signed
preview eligibility lookup. Keep advertisement off throughout a mixed-version
deployment. Before rollback, stop advertising and drain v2 leases while every
node still serves lookups. The advertisement switch controls discovery only.
If a node rejects a v2 lease anyway, renewals included, the phone drops what it
cached and sends that lease once more as v1.

The relay stores the lease generation that opted in, and the opt-in counts only
while that is still the lease's generation. A lease renewed as v1, by a phone
that stopped sending v2 or through a node on an older build, wakes for
everything again.

To roll back to a build without this change, turn
`BUZZ_PUSH_LEASE_V2_ADVERTISED` off first, then leave the
`push_leases.skip_aware_generation` column in place and start the older build
with `BUZZ_AUTO_MIGRATE=false`. That includes any older pod that restarts while
the rollout is still in progress: with automatic migration on, an older build
refuses to start on a database with a migration it does not know.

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
   `set_state` and `set_follow`) closes the carryover for the account. A
   `set_state` or `set_follow` leaves it open, so moving mutes over first is
   safe, and so would be a follow: a carried flag on a muted
   scope shows only once it is unmuted. From then on `carry_unread`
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
| `channel_heads` | conversation | newest top-level message with its arrival, text and latest edit |
| `thread_heads` | thread with a reply | newest reply with its arrival and text |
| `personal_read_frontiers` | person and scope | read position and the message it was read through, the message "mark unread from here" named, state, manual unread, when the person was last part of the thread, their change counter at their last write |
| `personal_read_accounts` | person | when unread tracking started, their change counter, when the NIP-RS carryover closed |
| `event_mentions` | person tagged in an event | now also the event's arrival and thread root, and when the person read it on its own (`read_at`) |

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
  moves the author's read position and, for a reply that earns attention,
  marks the thread as one the parent's author and the people tagged are part
  of. Only a relay with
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
- Threads you neither followed, muted nor flagged leave the list 30 days
  after you were last part of them.
- A follow on a thread with no reply yet cannot be read back: the list shows
  a thread only once it has a reply, and no other read returns a follow. So
  clients keep follows on NIP-RS and send no `set_follow` until a read by
  thread root (follow-up 10430-5) and writes that cannot overwrite a newer
  choice (follow-up 10430-6) exist.
- Mention rows written before this migration have no arrival time and are not
  listed or counted until the backfill below fills them, for the last 30 days.
- The unread mention total, and each page of the mention feed, examines at
  most 2,000 of the person's mentions, including ones for agents only, which
  are then left out.
- A thread a person was already listed in because a reply for agents only
  tagged or answered them stays listed until its 30 days pass, or the
  operator backfill rebuilds the person's rows; the rule applies to new
  writes.
- A read looks for a missing thread row in every thread on the person's
  list, but checks only the 512 most recently engaged threads for a stale
  one. For a person on more than 512 threads, an older thread whose row is
  stale (its write was lost, the row exists) stays stale until its next
  write, or a read that names it. A thread on the list only because it is
  followed, muted or flagged unread has no recent engagement time (a follow's
  is the epoch) and is checked last. This is the same loss as the lost-write
  limits above.
- The rebuild examines a conversation's newest 512 events and a thread's newest
  512 replies. A conversation whose newest 512 events hold no top-level message
  (a channel where everything since is reactions, edits or thread replies)
  shows no preview until a new one arrives.
- Each signal makes a device with the mention feed open read the feed's first
  page again, even for a write in an unrelated channel, because `since` does
  not name the mention rows whose read state changed. It is at most one read
  of the first page per coalesced read; later pages stay as they were until
  the feed is reopened. Until `since` names the mention rows that changed
  (follow-up 10436-4), clients should not subscribe to the signal.
- A `since` read walks all of the person's thread rows, live or not. They
  grow with every thread a person has ever been part of.
- At most 64 people tagged by one message, and 1,024 people per channel per
  write interval, are marked part of a thread.
- A thread stops being unread 30 days after you were last part of
  it, without a `since` change.
- 64 KiB write body; 1 MiB response, plus room for 1,000 rows' read
  anchors (about 0.19 MiB) on a `since` read. DB statement and lock
  deadlines and an eight-second request deadline bound the work.

Apply every migration this build ships (or the equivalent desired schema),
including 20261209170110. They include search's 0125 and 0126, described in
[the search deployment guide](opensearch-search-deployment.md). 0123 adds two nullable columns,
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
position is never returned.
0119's inline build is bounded; on a large `event_mentions` build the index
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
`message_id`, and `carry_unread`. Rows carry `read_through` and `unread_from`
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
authors may see those messages as unread, and threads they pulled people into
are missing from those people's lists until their next reply (Limits). v1
clients lose access to read state and keep their unsent intents until it
returns. Neither setting changes NIP-RS state or how NIP-RS requests are
processed. While enabled, v1 requests count against the signer's existing
API-call quota and share the existing writer database pool with other relay
work.

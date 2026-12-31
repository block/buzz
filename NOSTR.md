# Using Third-Party Nostr Clients with Buzz

Buzz is a Nostr relay that speaks NIP-29 (relay-based groups) natively. Third-party Nostr clients connect directly to `buzz-relay` using NIP-29 and NIP-42 authentication. The old NIP-28 compatibility proxy has been removed.

## Community scope

Buzz treats the relay URL/domain as authoritative for the community. Today's
single-relay deployment has exactly one community behind that URL, so existing
NIP-29 clients keep using the same WebSocket URL, event kinds, tags, and
HTTP/media/git paths. In a multi-community deployment, each community is reached
by its own domain or subdomain; the backend resolves the community from the host
before handling AUTH, EVENT, REQ, REST, media, git, search, or workflow traffic.

The Nostr wire format does not grow a tenant tag. Client-supplied `#h` tags still
name channels/groups and are checked against the host-derived community. Events
without `#h` — profiles, gift-wrapped DMs, membership notifications, lists,
status, long-form notes, workflow/system events, and other "global" streams — are
global only inside the connected community. A pubkey can join multiple
communities and repost its profile in each one; DMs and profiles do not inherit
across community domains.

---

## NIP-29 Direct

Connect any NIP-29 client straight to the relay.

### Quick Start

```bash
# 1. (Optional) Enable pubkey allowlist — must be set BEFORE relay startup
export BUZZ_PUBKEY_ALLOWLIST=true

# 2. Start the relay (auto-starts Docker services and runs migrations)
just relay &                         # relay on :3000

# 3. Add a pubkey to the allowlist (if enabled)
#    Insert directly — there is no CLI command for this yet.
PGPASSWORD=buzz_dev psql -h localhost -U buzz -d buzz -c \
  "INSERT INTO pubkey_allowlist (pubkey) VALUES (decode('<64-char-hex-pubkey>', 'hex'))"

# 4. Connect any NIP-29 + NIP-42 client to ws://localhost:3000
```

### What Works

| Feature | Status | Notes |
|---------|:------:|-------|
| **Group chat (kind:9)** | ✅ | Send/receive messages with `#h <channel-uuid>` tag |
| **Reactions (kind:7)** | ✅ | Standard NIP-25; channel derived from target event's `#e` tag (client `#h` ignored) |
| **Deletions (kind:5)** | ✅ | Standard NIP-09; self-authored only. `#h` optional, `#e` required |
| **User profiles (kind:0)** | ✅ | NIP-01 metadata; synced to users table (display_name, avatar, about, NIP-05). NIP-05 handles must canonicalize to this relay's domain — off-domain or invalid handles are silently cleared. If a NIP-05 handle collides with another user's (UNIQUE constraint), the handle is skipped but other profile fields (display_name, avatar, about) are still synced. |
| **Group creation (kind:9007)** | ✅ | NIP-29; include an `h` tag with the new channel id and a `name` tag, optional `visibility`, `channel_type`, label `t`, `unlisted` and `admin_adds` tags. The relay refuses a 9007 without `h`. It refuses a listed channel (open, not unlisted, stream or forum) whose name another listed channel already has, ignoring case and including archived ones: `invalid: an open channel named "<name>" already exists`. When the creator is an agent with a verified NIP-OA owner, a stream or forum create also adds that owner as a co-owner; DMs and groups don't. The NIP-CL `P` creator stays the signer. |
| **Add user (kind:9000)** | ✅ | Anyone in the channel except a guest or writer may add people, in open and private channels. Anyone may join an open channel themselves. In an open channel with `join_role = member`, a non-member may also add other people; in a private channel, a non-member cannot add anyone, including themselves. Adding someone else, or changing or restating someone else's role, is subject to the target's `channel_add_policy` (`owner_only`/`nobody` can block); self-add bypasses it. An owner or admin may give a new member the admin role; only an owner may grant owner. To change an active member's role, an owner may make any change except demoting the last owner; an admin may change roles other than owner and cannot grant owner; any other member or bot may make a guest a member or bot. A guest or writer cannot add anyone, and only an owner or admin grants or changes `writer` (see [Writer role](#writer-role)). With [`admin_adds`](#admin-only-adds) on, only owners and admins can add anyone or change a role. Nobody may use kind:9000 in a DM (see kind:41011) or an archived channel. A new member with no role tag gets the channel's `join_role`; a non-member adding themselves may ask for `join_role` or a lower role. One event may name up to 100 people: one `p` tag each, with an optional role as the `p` tag's third element (NIP-29), falling back to the event's `role` tag. Each person is checked and added on their own. When the event names several people, the OK message is `members: ` followed by JSON listing the non-empty `added`, `updated` (role changed), `already_member` and `rejected` (`[{"reason", "pubkeys"}]`) results. The event is refused only when it is malformed or nobody it names may be added; then one person keeps the single-add error, and several get `invalid: members: {…}`. The event and its membership changes are stored together, so an `error:` rejection stores nothing and the same event can be resent; a resent stored event returns `duplicate:` without results. Re-adding someone at their current role posts no second `member_joined` notice. |
| **Remove user (kind:9001)** | ✅ | Self-remove allowed (with last-owner guard). Removing others: owner/admin, or an active member removing their own agent. In a DM, any person in it may remove any agent; nobody may remove a person. Only a channel owner may remove another channel owner, except that an agent's first verified NIP-OA owner who is an active owner, admin or member (never a writer or guest) may remove that agent even when it is an owner. When the agent is the last owner, the same write makes the signer an owner first; the agent still cannot leave as last owner. |
| **Edit group metadata (kind:9002)** | ✅ | `name`/`about`/label `t`/`visibility`/`ttl`/`archived`/`join_role`/`unlisted`/`admin_adds` tags: owner/admin. `topic`/`purpose` tags: any member except a guest or writer. `auto_join` tag: relay owner/admin (see [Default channels](#default-channels)). A relay operator may also send a 9002 that changes only `name` on a listed channel, archived ones included, whatever its channel role, so that duplicate names can be repaired; the channel stays archived. The relay refuses a `name`, `visibility` or `unlisted` change that leaves a listed channel with a name another listed channel already has: `invalid: an open channel named "<name>" already exists`. The relay refuses a private-to-open `visibility` change while the channel has, or once had, a member who is neither the sender nor an agent the sender owns (NIP-OA); removed members count, because their posts stay in its history: `invalid: a private channel with other members cannot be made open; create a new open channel instead`. Buzz applies 9002 as a partial update: an absent tag leaves that setting unchanged. |
| **Admin delete event (kind:9005)** | ✅ | Event author can always delete own. Otherwise owner/admin required. Target must be in same channel. |
| **Group deletion (kind:9008)** | ✅ | Owner only. |
| **Leave group (kind:9022)** | ✅ | Any member. Last-owner guard prevents orphaned groups. |
| **Group metadata (kind:39000)** | ✅ | Relay-signed; always `d`, `name`, `t`, `P`, `created_at`, `join_role`; `public` or `private`; `restricted` and `closed` per the access flags below; `unlisted` when the channel is unlisted; `admin_adds` when only owners and admins can add people; `about` only if description non-empty; `hidden` for DM channels and private system channels; `auto_join` while the channel is a default channel |
| **Groups** | ✅ | kind:9007 `["channel_type", "group"]`: a named list of people, always open, never agents, and `admin_adds` on unless turned off. Read only by id (`#h`, or `#d` on 39000–39003) or with `#t:["group"]`. See [Groups](#groups). |
| **Unlisted channels** | ✅ | kind:9002 `["unlisted", "true"\|"false"]`, owner/admin, or at creation on kind:9007. An unlisted open channel is left out of every read that does not name it, for non-members: channel lists, kind:39000 without `#d`, messages, COUNT, NIP-50 search and artifact queries. Naming it by `#h` (or `#d` on 39000–39003) reads it, and kind:9021 joins it, as for any open channel. See [Unlisted channels](#unlisted-channels). |
| **Admin-only adds** | ✅ | kind:9002 `["admin_adds", "true"\|"false"]`, owner/admin, or at creation on kind:9007. While it is on, only owners and admins can add people (kind:9000) or change roles, and nobody joins on their own (kind:9021). See [Admin-only adds](#admin-only-adds). |
| **Group admins (kind:39001)** | ✅ | Relay-signed; `d`, channel type `t` and creator `P` tags + `p` tags with roles (`owner`, `admin`) |
| **Group members (kind:39002)** | ✅ | Relay-signed; `d`, channel type `t` and creator `P` tags + `p` tags for all members |
| **Membership notifications** | ✅ | kind:44100 (added) / kind:44101 (removed); relay-signed, community-global scope (`channel_id=None` inside the connected community) |
| **Presence (kind:20001)** | ✅ | Ephemeral; arbitrary status string (truncated to 128 chars); writes to Redis (`set_presence`/`clear_presence` on `"offline"`), then fan-out to local subscribers. In multi-community mode presence is scoped to the connected community. |
| **Agent presence (kind:20003)** | ✅ | Ephemeral; an owner's presence for the agents it owns, named by `p` tags (at most 256); `online`/`away` set and `offline` clears each agent's presence as its own kind:20001 would. Not fanned out. |
| **Typing indicators (kind:20002)** | ✅ | Ephemeral, not stored; published via Redis pub/sub (multi-node capable unlike presence fan-out) |
| **NIP-42 authentication** | ✅ | Proactive challenge; optional pubkey allowlist |
| **NIP-11 relay info** | ✅ | `GET /` with `Accept: application/nostr+json` |
| **Blossom media** | ✅ | `PUT /media/upload` (BUD-02), `GET /media/{sha256}.{ext}` (BUD-01). An upload's auth event may carry a `usage` tag ([NIP-B7-labels](docs/nips/NIP-B7-labels.md)) |
| **NIP-50 search** | ✅ | One-shot search REQs: `{"search":"query","kinds":[9],"#h":["<uuid>"]}` → relevance-sorted results → EOSE. Not registered as persistent subscriptions. HTTP `POST /query` also accepts `search_sort: "newest"` (advertised as `buzz-search-sort` in NIP-11 `supported_extensions`) for newest-first results, paged with `page`, and `search_from: "people"` or `"agents"` (advertised as `buzz-search-from`) to keep only messages people or agents wrote. An agent is an author with a stored NIP-OA owner, or the relay key, which signs workflow output. An unknown `search_from`, or one on a filter without search text or `search_has`, is refused with 400. `search_has` (advertised as `buzz-search-has` only while OpenSearch serves searches from an index that stores it) keeps messages that have every listed facet: `"link"` (a web link or a `buzz://message?`/`buzz://repo?` link, not attachments or mentions), `"image"`, `"video"`, `"file"`, `"media"` (image or video) and `"code"` (a fenced code block). A filter with `search_has` and no search text returns matching messages newest first. `search_has` is refused with 400 when a value is unknown, when the relay does not advertise it, for kinds the index does not hold, and with phrase (`"`), exclusion (`-word`) or `OR` search syntax. |
| **NIP-10 threads** | ✅ | WS-submitted replies with `["e","<root>","","reply"]` tags create `thread_metadata` atomically. Visible in REST thread queries. Unknown parents rejected. |
| **NIP-17 DMs (gift wrap)** | ✅ | kind:1059 accepted with ephemeral signing keys. Stored community-globally (`channel_id=None` inside the connected community). Delivered via `#p`-filtered subscriptions. Not indexed in search. |
| **DM discovery** | ✅ | DM creation emits kind:39000 (with `hidden` tag) + kind:44100 membership notifications. NIP-29 clients discover DMs via standard group discovery flow. |
| **Join request (kind:9021)** | ✅ | Open channels without [`admin_adds`](#admin-only-adds) only. Adds the joiner with the channel's `join_role` (`member` by default), emits system message + group discovery events + kind:44100 membership notification. Private channels rejected at ingest. The same body joins new community members to [default channels](#default-channels). |
| **Edits (kind:40003)** | ⚠️ | Works on the wire but Buzz-only — no standard NIP-29 client renders these |
| **Rich content (kind:40002)** | ⚠️ | Works on the wire but Buzz-only — no standard NIP-29 client renders these |

### What Doesn't Work

| Feature | Status | Why |
|---------|:------:|-----|
| **Create invite (kind:9009)** | ⚠️ | Accepted and stored, but side-effect handler is deferred (no-op with warning log) |
| **Group roles (kind:39003)** | ❌ | Defined in kind registry but not emitted by the relay |
| **DMs** | ⚠️ | NIP-17 gift wraps supported; NIP-04/NIP-44 not implemented. kind:10050 (DM relay list) deferred. |

### Pubkey Allowlist

When `BUZZ_PUBKEY_ALLOWLIST=true`, NIP-42 connections that authenticate with only a pubkey
(no API token) are checked against the `pubkey_allowlist` table. This lets you open the
relay to specific external Nostr identities without granting full access.

- Users with valid **API tokens** bypass the allowlist.
- **Fail-closed:** if the DB lookup fails, the connection is denied.
- Default: `false` (all authenticated pubkeys accepted).
- Auth failure returns generic `auth-required: verification failed` (no allowlist-specific message).
- Manage the allowlist via direct SQL (no CLI command yet):
  ```sql
  INSERT INTO pubkey_allowlist (pubkey) VALUES (decode('<64-char-hex-pubkey>', 'hex'));
  DELETE FROM pubkey_allowlist WHERE pubkey = decode('<64-char-hex-pubkey>', 'hex');
  SELECT encode(pubkey, 'hex'), added_at, note FROM pubkey_allowlist;
  ```

### Announce channels

Roles have the same permissions in every channel. A channel's settings
decide only who can join and which role a new person gets:

- `visibility` (`open` | `private`) decides who can find, join and read.
- `join_role` (`member` | `guest`; never `writer`) is the role a person gets when nobody
  picks one: a self-join (kind:9021, or a kind:9000 self-add), or a kind:9000
  add with no `role` tag. The default, `member`, keeps today's behavior.

An open channel with `join_role = guest` is an **announce channel**: anyone
can find, read and join it, but people who join are guests and cannot write.

What each role can do:

| Action | Guest | Writer | Member or bot | Admin / owner |
|--------|-------|--------|---------------|---------------|
| Read events, member list, channel metadata, search, canvas, git, huddles; receive push of channel content | Yes | No (it may count its own member-list entry, below) | Yes | Yes |
| Leave | Yes | Yes | Yes | Yes |
| Post chat messages, reply in threads, edit and delete own, react | No | Yes | Yes | Yes |
| Artifacts, canvas, forum, pins, typing, workflow messages, huddles | No | No | Yes | Yes |
| Topic, purpose (kind:9002) | No | No | Yes | Yes |
| Add people (kind:9000) | No | No | Yes, as member, guest or bot, unless `admin_adds` is on | Yes; only owners can grant owner |
| Push to the channel's git repositories | No | No | Yes | Yes |
| Name, about, visibility, TTL, `join_role`, `unlisted`, `admin_adds` | No | No | No | Yes |

A non-member may write only where joining would give a role that can write:
an open channel with `join_role = member` and `admin_adds` off. A refused write gets
`restricted: only members can post in this channel`.

### Writer role

`writer` is a write-only role for an integration that posts into a private
channel: a leaked key can add messages, but cannot read the channel. A writer
is a channel member who can post chat messages (kinds 9 and 40002), reply in
threads, react (kind:7), edit its own chat messages (kind:40003) and delete its
own chat messages and reactions (kind:5 or 9005), and who can leave. What it
wrote before it became a writer follows the same rule: it cannot edit or delete
its forum posts or artifacts. It cannot read: nothing in a
private channel is returned to it by REQ, `/query`, `/count` (except its own
member-list entry, below), search, thread windows, git, huddles or the
membership snapshot, no channel content is pushed
to it, and no live channel event is delivered to it. Membership notices about its own
membership (kind:44100 and 44101) are still delivered; they reveal only the
channel id, type and actor. Anyone, a writer included, may count their own entry in the
member list: a COUNT or `/count` of kind:39002 for one channel (`#d`) filtered
to their own pubkey (`#p`), with no other constraint but `limit`, answers 1
from the roster while they hold a role, so an integration can check its
membership before it posts. For a writer the list itself, and anyone else's
entry, stay unreadable. In a private channel its REQs for the channel
are refused like a non-member's. Every write that is not in the list above
needs a role that can write the channel, so a writer cannot do it: forum posts,
pins, canvas, artifacts, huddles, typing and the rest. In a private channel the
relay refuses such an event with `restricted: not a channel member`, the same
text a non-member gets; in an open channel it refuses with
`restricted: only members can post in this channel`. Kinds 9000, 9001 and 9002
are checked by their own validators and refuse a writer with their own authority
error, for example `only members can add people in this channel` for an add.
The add refusal is the same whether or not the person named has a row.

Only an owner or admin grants it, with kind:9000 `["role", "writer"]`, and only
an owner or admin changes a writer's role. An owner or admin can remove a
writer, as can a member who owns the writer agent, the same as for any agent
they own; a writer can leave. Nobody gets it by
joining: `join_role` cannot be `writer` (kind:9002 refuses it), and a
self-add that asks for `writer` is refused. A member who becomes a writer loses
read access at once: the relay drops the member's cached access and closes its
open subscriptions for the channel. A writer cannot be in a DM.

In an open channel a writer still reads whatever any non-member reads; the role
changes nothing there except that its writes follow the writer rules. The role
matters in private channels.

The member list (kind:39002) lists the writer with role `writer`, for the
members who can read it. The admins list (kind:39001) names only owners and
admins, so a writer never appears there. Clients that do not know the role show
it as an unknown string.

Limits for a writer's client. A writer reads nothing, so a `buzz-cli` command
that reads before it writes fails for a writer in a private channel, although
the write it prepares would be allowed. A plain `messages send` works. These
do not:

- `messages send` with an `@` in the text (the mention check reads the member
  list, kind:39002), or with `--mention` or a `nostr:` reference in the text
  (the same read);
- `messages send --reply-to` (it reads the parent event to build the thread
  tags);
- `messages edit`, `messages delete` and `reactions remove` (each looks up an
  existing event first).

`reactions add` still works, but its lookup of the target's author finds
nothing, so the reaction carries no `p` tag for that author. A client that
knows the ids can sign the events itself: replies with their thread tags,
reactions, and edits and deletions of its own events are checked by the relay
as the author's own and need no read.

Rollout: deploy a relay with this change before anyone grants `writer`. A relay
without it reads an unknown role as a member's, so a writer row would be read
authority there. Do not roll back while a `writer` row exists.

Other rules:

- A non-member adding themselves with kind:9000 may ask for `join_role` or a
  lower role. A higher role is refused.
- While `admin_adds` is off, any member who can write (member, bot, owner or
  admin) can make a guest a member with kind:9000 (`role` `member`). This is the same for a person and
  an agent. Owners and admins can make other role changes, except that only
  owners may grant ownership or change an owner's role. Admins cannot promote
  themselves or anyone else to owner. Only owners may remove other owners;
  owning an agent does not override its channel-owner role. The last-owner
  guard still applies to owner demotion and departure.
- The human owner of an agent can edit (kind:40003) and delete (kind:9005)
  that agent's messages, also as a guest or a non-member. This is existing
  behavior. It lets a person correct or remove what their agent posted; it
  does not let them post.
- Owners and admins change the setting with kind:9002
  `["join_role", "guest"]` or `["join_role", "member"]`. A missing tag means
  "no change". Changing it does not change anyone's role: existing members
  can still write after a change to `guest`, and existing guests stay
  read-only after a change to `member`. A stored value the relay does not
  know is treated as `guest`.

kind:39000 publishes the NIP-29 access flags from these settings, and an
explicit `["join_role", ...]` tag so clients can tell what joining gives:

| `visibility` | `join_role` | `private` | `public` | `restricted` | `closed` |
|--------------|-------------|-----------|----------|--------------|----------|
| open | `member` | | ✓ | | |
| open | `guest` | | ✓ | ✓ | |
| open, `admin_adds` on | either | | ✓ | ✓ | ✓ |
| private | either | ✓ | | ✓ | ✓ |

`admin_adds` adds `restricted` and `closed` to an open channel, since a
non-member can neither join it on their own nor write in it.

### Listed channel lookup

Relays advertising `buzz-channel-name` in NIP-11 `supported_extensions`
accept this one-shot WebSocket REQ after authentication.

```json
["REQ", "lookup", {"kinds":[39000], "authors":["<relay public key hex>"], "#t":["buzz:channel-name"], "#n":["build-alerts"], "limit":2}]
```

Send exactly one filter in this form. The `#t` marker together with `#n`
selects this query mode. The values are query parameters and need not occur
on the event. Use one name (1–255 characters, no NUL, no display prefix).
Matching ignores ASCII case and treats wildcards literally.

The relay checks the connection's community, read permission and token scope.
Only listed, undeleted, unarchived public streams and forums without the
NIP-29 `closed` flag qualify, even for members. A hit returns the current
relay-signed kind:39000 `EVENT` followed by `EOSE`. There is no live subscription.
Verify the signature, author, name, flags, type and UUID before using the result.

The relay sends `CLOSED` with `not-found: no matching listed channel` for
no visible match or `invalid: ambiguous listed channel name` for multiple
matches. Missing or stale metadata on an eligible channel is a read error.
An empty `EOSE` from an older relay, a notice, or any other refusal leaves
the result unknown. Clients must not cache those responses as misses.

### Unlisted channels

An **unlisted** open channel works like a link-shared document: anyone in
the community who has its id (for example from a shared link) can read it
and join it, but it does not show up for people who are not members.

- Owners and admins set it with kind:9002 `["unlisted", "true"]` and clear
  it with `["unlisted", "false"]`. A missing tag means "no change". It can be
  sent in the same event as `["visibility", "open"]`, so a private channel
  becomes open and unlisted in one step.
- kind:9007 also takes `["unlisted", "true"|"false"]`, so a channel can
  start unlisted; a missing tag means listed. Any other value is refused
  before the event is stored, as on kind:9002.
- For a non-member, an unlisted open channel, of any type, is left out of
  every read that does not name it: a filter without `#h` (including
  kind:39000 discovery without `#d`, and the system-channel opt-in by `#P`
  or `#t:["system"]`), COUNT, NIP-50 search, artifact queries and the
  channel list. A filter that names it by `#h`, or by `#d`
  on a filter whose kinds are all 39000–39003, reads it under the ordinary
  open-channel rules. This is the same "named-only" rule that applies to
  system channels ([NIP-CL](docs/nips/NIP-CL.md)).
- Joining (kind:9021) and posting work as on any open channel; `join_role`
  still decides what a joiner gets.
- Members see it everywhere, as before.
- The flag is stored on its own and matters only while the channel is open.
  Private channels are already invisible to non-members. A private channel
  can be marked unlisted ahead of time, so opening it later never lists it.
- kind:39000 carries a bare `["unlisted"]` flag whenever the setting is on,
  whatever the visibility. It does not add NIP-29 `hidden`: the metadata
  stays readable by id.
- Relays that support it advertise `buzz-unlisted-channels` in NIP-11
  `supported_extensions`. An older relay applies `["visibility", "open"]`
  and ignores `unlisted`, so a client must check for it before opening a
  channel as unlisted.
- Unlisted is not an access control. Anyone with the id can read the channel.

### Admin-only adds

With **admin-only adds** on, a channel's owners and admins decide who is in
it. Nobody else can add people, and nobody can join on their own. The
setting is `admin_adds` on the channel, off by default.

- Owners and admins set it with kind:9002 `["admin_adds", "true"]` and clear
  it with `["admin_adds", "false"]`. A missing tag means "no change".
- kind:9007 also takes `["admin_adds", "true"|"false"]`, so a channel can
  start with it on; a missing tag means off. Any other value is refused
  before the event is stored, as on kind:9002.
- While it is on, a kind:9000 from anyone but an owner or admin is refused
  (`only owners and admins can add people to this channel`) if it would add
  someone or change a role. A kind:9000 from a member who can post that
  repeats an active member's current role, or from a guest naming
  themselves, succeeds and changes nothing. A kind:9021 from a non-member is
  refused with `restricted:` and the same message; one from an active member
  succeeds and changes nothing.
- It stacks on top of the other rules: `visibility`, `join_role` and each
  agent's `channel_add_policy` still apply to an owner's or admin's add.
- A non-member cannot post or join a huddle in such a channel, since they
  could not join it. A private ephemeral huddle with it on does not
  auto-add members of its parent channel either.
- Such a channel cannot be a [default channel](#default-channels): a
  kind:9002 that sets `auto_join` to `true` while `admin_adds` is on, or is
  turned on in the same event, is refused.
  Turning `admin_adds` on in a default channel is allowed and keeps the
  stored `auto_join` value, but the relay stops joining new members to it
  and kind:39000 drops the `auto_join` tag until `admin_adds` is off again.
- The relay decides it under the channel's membership lock, the same lock a
  change to the setting takes, so an add racing a change is decided on the
  setting that wins.
- kind:39000 carries a bare `["admin_adds"]` flag while it is on, and NIP-29
  `restricted` and `closed`.
- Only stream, forum and group channels take it, and a group has it on by
  default. On any other type, a kind:9007 that turns it on, or a kind:9002 with an
  `admin_adds` tag of either value, is refused: `admin_adds is only available
  on stream, forum and group channels`.
- It is refused on a starter channel: an open, unarchived stream named
  `general` or `welcome-everyone` (trimmed, ignoring case). A kind:9007 or
  kind:9002 that would leave such a channel with `admin_adds` on, including
  a rename, opening or unarchiving, is refused:
  `admin_adds is not available on the general and welcome-everyone
  channels`.
- Each change is announced by one kind:40099 `admin_adds_changed` system
  message in the channel.
- Relays that support it advertise `buzz-admin-adds` in NIP-11
  `supported_extensions`. An older relay ignores the tag, so a client must
  check for it before turning the setting on.
- `buzz channels create --admin-adds` and `buzz channels update --channel
  <uuid> --admin-adds true|false` set it; `buzz channels get` shows it.

### Default channels

A community's owners and admins can mark a channel as a **default channel**:
one the relay joins every new community member into. The setting is
`auto_join` on the channel.

- Only a *relay* owner or admin (the NIP-43 roster role, not a channel role)
  can change it, with kind:9002 `["auto_join", "true"]` or
  `["auto_join", "false"]`. The actor need not be a member of the channel.
  A missing tag means "no change".
- It is accepted only on a `stream` channel the event leaves open, and `true`
  also needs it unarchived. `false` is refused on a private channel too: the
  actor need not be a member, so neither value may write into a channel they
  cannot read. The relay decides this in the same transaction as the other
  kind:9002 changes, so one event may open a channel and flag it. Making a
  flagged channel private or archiving it is allowed and leaves the stored
  value in place; to take a private channel out of the defaults, clear the
  flag before making it private or once it is open again.
- kind:39000 carries a bare `["auto_join"]` tag only while the setting is
  effective: set, open, unarchived and without `admin_adds`. What the event says is what the relay
  does, so a client never has to combine the flag with the access flags.
- Nothing is a default channel until someone asks for it: new channels and
  existing channels start with `auto_join` off. `buzz channels update
  --channel <uuid> --auto-join true` sets it.

Every change is announced by one kind:40099 `auto_join_changed` system
message in the channel.

When someone becomes a community member (an invite claim or a kind:9030 add)
the relay joins them to every effective default channel as a self-join: the
body of kind:9021, so the channel's `join_role` applies and the channel gets
its `member_joined` kind:40099, kind:39002 and kind:44100. There is no cap on
how many channels that is: whatever carries the kind:39000 tag is joined, and
the work a new member costs grows with the number of channels an owner or
admin flags. On a community that requires relay membership, the relay does
this once, at that moment, and never again on login or reconnect, so a later
kind:9022 leave stands. A kind:9030 add is
made by someone else, so the new member's `channel_add_policy` applies first,
as it would to that actor's kind:9000: if it refuses them, no default channel
is joined. The claim response waits for the joins, and a claimer who
disconnects before it arrives does not cut them short. A channel that fails
to join, or an add the member's policy refuses, is logged and counted
(`buzz_auto_join_failures_total`), not retried: the kind:39000 tag is the
record a client reconciles against. That includes a channel archived or made
private while the join runs: the membership write decides both again under
the channel's locks, so the member is not added and nothing is announced.
`buzz-admin add-member` writes the roster row only and
does not join default channels.

A community that does not require relay membership has no roster insert to
join people at, so there the relay joins a person when it admits their
WebSocket AUTH, after the OK, to every effective default channel they have
never been a member of. "Never a member" is the channel's own membership
history: a kind:9022 leave or a kind:9001 removal keeps the row, so the
person is not joined back, and a new device or another relay pod finds the
row and does nothing. The check runs again under the channel's membership
lock, so two admissions of the same person join them once. A channel flagged
later is joined on each person's next admission. Agents are skipped: an AUTH
with a NIP-OA owner, a NIP-FI agent token, or a stored agent owner joins
nothing. A membership write that fails leaves no row, so the next admission
tries that channel again.

### Groups

A **group** is a named list of people, for example "design reviewers". Other
features can then refer to the list instead of to each person. A group is a
channel of type `group` (kind:9007 `["channel_type", "group"]`), and the
relay always keeps three rules for it:

- **Open.** Anyone in the community can read its name, description and
  members (kind:39000–39002). A create or edit that would make it private is
  refused (`invalid: a group is always open`), and so is one that would make
  it unlisted (`["unlisted", "true"]`) or give it a `ttl`, since either would
  hide the group from people who are not members.
- **Adds follow `admin_adds`.** `admin_adds` is on by default and can be
  turned off, at create or by edit (`["admin_adds", "false"]`). While it is
  on, only owners and admins add people or change a role, and nobody can
  join on their own (kind:9021). Once it is off, `join_role` and the channel
  rules apply as in any open channel: a person can join with kind:9021 and
  gets `join_role`, and a member can add people with kind:9000. Members can
  leave (kind:9022), and owners and admins remove people with kind:9001.
- **People only.** A group's members are people, never agents. The relay
  refuses a kind:9007 group create from an agent or naming an agent in a `p`
  tag, refuses each person a kind:9000 names who is an agent or asks for
  the `bot` role, and refuses a kind:9021 from an agent, with `a group's
  members must be people, not agents`. An
  agent here is a pubkey whose owner the relay has recorded from a NIP-OA
  owner attestation or a NIP-FI agent token. The check runs when someone is
  added, so a key added before its owner is first recorded counts as a
  person and stays in the group. A group takes no posts, so a kind:9000 that
  asks for the [`writer`](#writer-role) role is refused too, with
  `a group has no writer role`.

Anyone can create a group and becomes its owner. A group takes only the
kinds that manage it: kind:5, 9000, 9001, 9002, 9005, 9007, 9008, 9021
and 9022, each with empty content. A kind:9021 join follows the channel
rules. With `admin_adds` on, the relay refuses every join, a member's
included, with `restricted: only owners and admins can add people to this
channel`. Anything else naming a group, such as a message, forum post,
canvas or huddle event, is refused with `invalid: a group is a list of
people and takes no posts`. The same holds for the other
ways in: a workflow (kind:30620) saved in a group or posting into one,
joining a huddle in a group, and ephemeral events such as typing indicators.
A sender who is not a member, a guest, or anyone writing to an archived
group gets that earlier refusal instead. A reaction takes its channel from
its target, so one on a group event gets the reaction's own refusal,
`invalid: reaction target event not found`.

Who added or removed whom is public, like the members themselves: the
kind:9000, 9001, 9021, 9022 and 9007 events that changed a group stay
readable by `#h`. The relay stores no kind:40099 join, removal or leave notices in a
group, an operator's kick included.

Group names are unique among groups, ignoring case:
`invalid: a group named "<name>" already exists`. Names are compared after
dropping a leading `#` and surrounding whitespace, so `#design` and `design`
are the same name, but `@design` is a different one. An archived group keeps
its name, and a deleted group releases it. A group may still share a name
with a stream or forum.

Owners and admins can also archive a group or set `["join_role", "guest"]`,
as on any channel. While a group is archived, nobody can be added or
removed, but members can still leave, and a kind:9002 can unarchive it.
`join_role` is the role a person gets when they join, or when the kind:9000
that adds them names none. It matters inside a group too: a guest cannot
edit its `topic` or `purpose`.

Groups are **named-only**, like system channels
([NIP-CL](docs/nips/NIP-CL.md#groups)): every read that does not name them
leaves them out, so they never show up as chats in clients that do not know
about them. To find them:

| To find | Filter |
| --- | --- |
| All groups | `{"kinds": [39000], "#t": ["group"]}` |
| My groups | `{"kinds": [39002], "#p": ["<me>"], "#t": ["group"]}`, then their kind:39000 by `#d` |
| One group, and its members | `{"kinds": [39000, 39002], "#d": ["<group id>"]}` |

The label `group` is reserved, so `#t:["group"]` matches only groups on a
relay with this feature. A channel created before then may carry the label,
so a client still reads the type from the first `t` tag.

A relay that creates groups advertises `buzz-groups` in NIP-11
`supported_extensions`. A relay that does not refuses a kind:9007 with
`["channel_type", "group"]` with an `invalid:` reason, and still enforces
every group rule on groups it already holds. An operator turns creation off
with `BUZZ_GROUPS_ENABLED=false`; the reason is then `invalid: group creation
is turned off on this relay`. A client offers groups, creating, listing and
managing them, only on a relay that advertises `buzz-groups`.

The CLI manages groups with `buzz groups create|list|get|update|add|remove`.

#### Mentionable groups

Every group has a **handle**, the name people type after `@` to mention it:
1 to 64 characters of lowercase `a-z`, `0-9` and `-`. Handles are unique
among a community's groups, ignoring case; an archived group keeps its
handle. A group may also be **mentionable**, off by default. A message
names a mentionable group with a `["g", "<group id>"]` tag.

- Owners and admins set both with kind:9007 or kind:9002:
  `["handle", "<handle>"]` and `["mentionable", "true"|"false"]`. A missing
  tag means "no change" on kind:9002 and off on kind:9007. A handle is
  stored lowercase, without a leading `@`; anything else that is not a valid
  handle is refused before the event is stored. Only groups take either tag:
  `invalid: handle and mentionable are only available on groups`.
- A group created without a handle gets one from its name: its ASCII letters
  and digits lowercased, every other run of characters made one `-`, cut to
  64 characters, or `group` when nothing is left. If another group holds it,
  the group gets the lowest free suffix: `design-2`, `design-3`, and so on.
  A handle the event names that another group holds is refused:
  `invalid: a group with handle "<handle>" already exists`. Renaming a group
  keeps its handle.
- kind:39000 publishes `["handle", "<handle>"]`, and while the group is
  mentionable, not archived, and the relay has group mentions on, a bare
  `["mentionable"]` and a `["t", "mentionable"]` after `P`, so
  `{"kinds": [39000], "#t": ["mentionable"]}` finds every mentionable group;
  that filter opts in to groups like `#t:["group"]` does. Because it follows
  `P`, it is never read as a label. A stream or forum may still carry a
  `mentionable` label, so a client lists a channel as a mentionable group
  only when its first `t` is `group` and it has the bare flag. A read
  returns at most the relay's NIP-11 `max_limit` events, so a client pages
  with `until` plus `before_id` (the last event's `created_at` and `id`) to
  list them all; `until` alone can skip events that share a second. A
  group's label stored as `mentionable` is not published; a stream or forum
  keeps publishing it. A kind:9007 or kind:9002 that sends
  `["t", "mentionable"]` for a group, as a client that reads every `t` after
  the first as a label does, has it dropped before labels are counted; sent
  alone, it clears the group's labels, like `["t", ""]`.
- A connection whose token is limited to some channels may still read the
  stored kind:39000 of every mentionable group, as it may look up a profile
  to `p` someone: a filter whose only kind is 39000 and that has
  `#t:["mentionable"]`, alone or with the group's `#d`, reads them, so only
  snapshots that still advertise the group are returned. `#t` must hold
  only that value. It reads nothing else of a group outside its channels:
  not its members (kind:39002), no group that is not mentionable, and no
  later kind:39000 of such a group live.
- A group created before handles existed has no handle until an owner or
  admin sets one, turns `mentionable` on, or edits its name, about, labels,
  `join_role` or another column setting; that edit stores its default.
  Archiving, unarchiving and topic or purpose edits alone do not. So a
  mentionable group always has a handle, and a published handle never
  changes unless an owner or admin changes it.

An operator turns group mentions on with `BUZZ_MENTIONABLE_GROUPS=true`;
they are off by default. Turn them on only after a Stable desktop with group
mentions has shipped: an older Stable desktop's Retry can resend a group
mention under a stale label. While they are off the relay refuses to turn
`mentionable` on (`invalid: mentionable groups are turned off on this
relay`) and publishes no group as mentionable; handles, and turning
`mentionable` off, still work. The flag is evaluated when kind:39000 is
written, so a group's snapshot written before the switch changed keeps its
old flag until the group's next edit.

While group mentions are on, a message (kind:9 and kind:40002), an edit
(kind:40003), a forum post (kind:45001) or a forum comment (kind:45003) in a
channel may carry up to 32 distinct `["g", "<group id>"]` tags, each naming
a mentionable, unarchived group of the same community by its id in
canonical lowercase hyphenated form; like a `p` mention, this does not
depend on a channel-scoped token's channels. A DM is a channel here, as it is
for `p`: a group mention there reaches only those of the group's members who
are in that DM. Anything else is refused
before the event is stored with
`invalid: g tag must name a mentionable group in this community`, the same
reason whether the group is missing, private, archived, not mentionable
or in another community; more than 32 groups is refused
with `invalid: at most 32 groups may be mentioned in one event`. On every
other kind, `g` tags mention nobody, and the relay leaves them alone. While
group mentions are off, they mention nobody on any kind (docs/buzz-push.md
says what a push still queued when they are turned on does). Global kinds keep `g` for other uses, such as
a NIP-52 geohash.

For opted-in leases (`groups: true`, advertised as `buzz-push-groups`; see
docs/buzz-push.md, Group mentions), push (NIP-PL) treats each member
of a group that an event tags with `g`, except the event's
author, as `p`-tagged: `#p` lease filters match them, a group
member who is not in a listed channel is woken there as a mentioned
non-member is, and each member the group adds counts once toward
`p_tags_max`, beside the event's own `p` tags. Only members who were in the
group when the relay received the event count: someone who joins the group
later is never woken for earlier messages, and leaving and rejoining moves
the start to the rejoin. Turning `mentionable` off, or archiving the group,
does not take back a mention the relay already accepted; deleting the group
does. As for `p`, a mentioned non-member's wake is delivered
while the channel is still listed.

### Community maintainers

A community member has one role (`owner`, `admin` or `member`) and any number
of **grants**. Grants are independent of community and channel roles.

- `maintainer` — identifies a community channel curator. Individual channel
  operations document when they consult this grant.

A relay that supports grants lists `buzz-community-maintainers` in NIP-11
`supported_extensions`.

Owners and admins appoint them with **kind:9034**, `["p", <member>]` and
exactly one `["grant", "maintainer", "true"|"false"]` tag. The relay refuses
a kind:9034 with no `grant` tag or more than one. The target must already
be a member of the community. An owner may change the grants of admins and
members; an admin only of members; nobody changes an owner's. The relay
decides the sender's and the target's roles with both roster rows locked, so
a demotion or removal racing the change either refuses it or waits for it.
Transferring community ownership demotes the outgoing owners to `member` and
clears their grants; the new owner keeps theirs. A kind:9032 role change and
owner rotation at relay startup change only the role. The kind:13534 roster
lists each grant as `["grant", <pubkey>, <grant>]` after every `member` tag.
A relay older than this feature that rebuilds the roster leaves the `grant`
tags out until the next change. The relay records grant changes in its
membership table and publishes them in the roster.

### Group Discovery

The relay emits NIP-29 group state events when channels are created, updated, or membership changes.
[NIP-CL](docs/nips/NIP-CL.md) defines the channel identity tags on these events and how clients
use them to find channels.
All discovery events include a `d` tag set to the channel UUID (NIP-29 addressable event convention):

| Kind | Tags | Content |
|------|------|---------|
| **39000** | `d=<uuid>`, `name`, `t=<channel_type>`, `P=<creator>`, `created_at=<unix seconds>`, `join_role` (always); `public` or `private`; `restricted` (private channels, `join_role=guest`, and `admin_adds`); `closed` (private channels, and `admin_adds`); `unlisted` (unlisted channels); `admin_adds` (see [Admin-only adds](#admin-only-adds)); `about` (if description non-empty); `hidden` (DM channels and private system channels); `auto_join` (open, unarchived channels with the setting on and without `admin_adds`, see [Default channels](#default-channels)) | Group metadata. The access flags follow the channel settings (see [Announce channels](#announce-channels)). |
| **39001** | `d=<uuid>`, `t=<channel_type>`, `P=<creator>`, `p` tags with role label (`owner`, `admin`) | Admin list |
| **39002** | `d=<uuid>`, `t=<channel_type>`, `P=<creator>`, `p` tags for all members | Member list |

On all three kinds the channel type `t` tag comes first, then one `t` tag
per channel label, then `P`. Clients read the first `t` value as the
channel type. `P` is
the public key that signed the channel's kind:9007. The relay writes it
from the database, and it does not change when ownership moves. Uppercase
`P` follows NIP-22, NIP-34 and NIP-72, where it names the author of the root
object; lowercase `p` already lists members and DM participants on these
kinds.

kind:39000 also carries `["created_at", <unix seconds>]`: the time the
channel was created. The event's own `created_at` is the time of the last
edit, so use the tag to find the older of two channels.

**Channel labels.** A label groups channels across channel types, for
example `["t", "workspace"]`. Set labels with `["t", <label>]` tags on
kind:9007. On kind:9002 the `t` tags replace the whole set, and
`["t", ""]` with no other `t` tag clears it; a kind:9002 without `t` tags
leaves the labels as they are. Only an owner or admin may change labels.
The relay refuses a label set with more than 8 distinct labels, a label
that is not 1-64 characters from `a-z`, `0-9`, `.`, `:` and `-`, or a
label equal to a channel type name (`stream`, `forum`, `dm`, `workflow`,
`system`, `group`).

**System channels.** A channel with `channel_type` `system` exists only for
access control, for example to hold config that only an agent and its owner
can read. It is an ordinary channel in every other way, but queries leave it
out unless they ask for it:

- A filter that does not name it, for example a REQ with no `#h`, a COUNT,
  a NIP-50 search, or kind:39002 `#p:[me]`, does not return it. Such a
  filter returns only the legacy channel types (`stream`, `forum`, `dm`,
  `workflow`), so a channel type added later is also left out.
- A filter that names it with `#h`, or with `#d` on kinds 39000–39003, reads
  it under the ordinary rules: the reader is a member, or it is open. A
  channel of a type added later is read the same way.
- A filter on kinds 39000–39003 with `#t:["system"]` or any `#P` also
  returns the system channels the reader can read, then matches as usual.
  It does not return channels of a type added later.
  For example, `{kinds:[39000], #P:[<creator>], #t:[<label>]}` finds one
  creator's labeled channel, system or not. Values in one tag filter
  combine with OR, so `#t:["system", <label>]` does not mean "a system
  channel with this label".

Push notifications use the same rule: a lease filter pushes events from a
system channel only when its `#h` names that channel. Push also requires
membership, except that a message in a listed channel wakes a non-member it
`p`-tags (see `docs/buzz-push.md`). Every kind:44100/44101
membership notification carries its channel type as `t`, and a filter without
`#t` sees only the legacy types, so system channel notices reach only a filter
with `#t:["system"]` (see NIP-CL).

Events are stored **channel-scoped** so access control applies — private channel member lists are
only visible to members. Discover groups via historical REQ:

```bash
# All groups you can see
nak req -k 39000 --auth --sec <privkey> ws://localhost:3000

# Specific group's members (filter by d tag)
nak req -k 39002 --tag "d=<channel-uuid>" --auth --sec <privkey> ws://localhost:3000
```

> **Note:** Channel-scoped storage means live global subscriptions (`{kinds:[39000]}`) won't
> receive these via fan-out. Clients discover groups via historical REQ queries. Live push for
> open-channel discovery is a future enhancement. A group-state filter that names channels by
> `#d` (`{kinds:[39000], "#d":[<channel-uuid>]}`) does receive later replacements for the named
> channels it may read, after EOSE.

### Membership Notifications

The relay emits relay-signed notifications when members are added or removed:

| Kind | Meaning | Tags | Scope |
|------|---------|------|-------|
| **44100** | Member added | `p` = target pubkey, `h` = channel UUID | Community-global |
| **44101** | Member removed | `p` = target pubkey, `h` = channel UUID | Community-global |

Each notice also has `t` = the channel type (`stream`, `forum`, `dm`,
`workflow`, `system`, `group`). A filter with `#t` gets only the types it
names. A filter without `#t` gets only `stream`, `forum`, `dm` and
`workflow`, and so does an untagged notice stored before the tag existed
(NIP-CL).

Stored community-globally (`channel_id = None` inside the connected community) so agents and clients can subscribe without knowing channel
UUIDs in advance. Client-submitted kind:44100/44101 events are rejected — only the relay keypair
may sign these.

> **Subscription constraint:** Global REQs that can match p-gated kinds (44100, 44101, 1059) **must**
> include a `#p` filter where **all** `#p` values match the authenticated pubkey. The relay rejects
> subscriptions that omit `#p` or include other pubkeys (prevents eavesdropping on others' membership
> changes and DMs). Error: `restricted: p-gated events require #p matching your pubkey`.

```bash
nak req -k 44100 -k 44101 --tag "p=<your-hex-pubkey>" \
  --auth --sec <privkey> ws://localhost:3000
```

### Workflow Owner Attribution

A workflow message is a kind:9 event that the relay signs and marks with
`["buzz:workflow", "true"]`. Its first `p` tag is `["p", <owner>, "", "owner"]`,
which names the workflow's owner for display. This tag is attribution, not a
mention, so `#p` filters do not match it. This is a deliberate exception to
NIP-01, applied to live subscriptions, history and push leases alike, so a
bounded `#p:[me]` read returns the messages that really mention you. A
workflow that mentions its owner also carries a plain `["p", <owner>]`, which
`#p` matches as usual. To find a workflow's messages by owner, read the tags
of the channel's messages: `buzz:workflow-owner` also names the owner. A
marked `p` tag on any other event, for example a kind:39002 member list role,
matches `#p` normally. See `docs/buzz-push.md` for the push rules.

### Workflow Identity

Every workflow message carries exactly one `["buzz:workflow-id", <id>]` tag
that names the workflow that sent it. Channel messages, threaded replies and
DMs all carry it. `<id>` is the workflow's UUID in hyphenated lowercase form,
for example `0f8fad5b-d9cb-469f-a165-70867728950e`.

`<id>` is the `d` value of the workflow's kind:30620 definition, with one
exception: a workflow whose ID the relay assigned. The list that ends this
section describes it, and there the tag matches no definition. Otherwise the
`buzz:workflow-owner` value and this ID together give the definition's
coordinate, `30620:<owner>:<id>`. Use both: the ID alone does not name a
definition.

A workflow has one live definition, at that coordinate. The relay accepts a
definition only when its `d` is the workflow's UUID in hyphenated lowercase
form. It rejects any other spelling of the UUID, such as uppercase,
unhyphenated, braced or `urn:uuid:`, with
`invalid: workflow_id must be a lowercase hyphenated UUID`. Earlier relays
accepted those spellings and stored each as a separate definition of the same
workflow. The relay treats such stored definitions as follows:

- a save retires every definition the owner stored under another spelling of
  that UUID, in the same transaction that stores the new definition and
  updates the workflow that runs. A save that fails changes none of the
  three;
- a delete through any spelling of the coordinate removes the workflow and the
  definitions under every spelling. Like any deletion, it does nothing when a
  live definition is newer than the deletion request;
- until the owner's next save or delete, a definition stored under another
  spelling stays readable at its own coordinate. If it is the newer one, it
  holds the YAML the workflow runs, and the coordinate formed from this tag
  returns the older definition or none.

The tag carries nothing else about the workflow: not its channel, its name or
the run that sent the message. A definition is scoped to a channel by its `h`
tag and the relay returns it only to people who can read that channel, so a
client offers a way to open the workflow only when it can read the definition
at that coordinate.

The ID is an opaque identifier. Everyone who can read the message can read it,
including a DM recipient who cannot see the workflow, and it grants no access.
The relay authorizes each operation that takes a workflow ID separately:

- reading the definition or the run history requires read access to the
  workflow's channel;
- starting a run by hand requires being the workflow's owner;
- starting a run through `/hooks/{id}` requires the workflow's webhook secret;
- saving the definition requires being the workflow's owner, and deleting it
  requires being the owner or the owner of the agent that owns it.

The tag does disclose two things to everyone who can read the message:

- Which messages one workflow sent. The ID is the same on every message a
  workflow sends, in every channel and DM, so a reader can group messages by
  workflow. `buzz:workflow-owner` alone groups them only by owner.
- Whether the workflow still exists. The relay keys workflows by ID alone, so
  it refuses to save a definition under an ID that another owner or channel
  holds, with `forbidden: workflow belongs to a different owner or channel`.
  Anyone who may post in some channel can therefore test an ID by saving a
  definition under it in that channel. While the workflow exists, the save is
  refused and the refusal says nothing else about the workflow.

That test is not passive. Once the workflow has been deleted, the same save
succeeds: it stores a definition in the prober's channel, and the prober now
holds the ID. Deleting a workflow does not reserve its ID, so the relay then
refuses the former owner's attempt to save under that ID again.

Holding the ID gives the prober a new workflow of their own and nothing of the
old one, whose definition, run history and webhook secret were deleted with
it. Messages the old workflow sent still pair the ID with its owner, and that
coordinate now names no definition. A client that reads the definition at the
full coordinate before it uses the ID anywhere else is therefore never led to
a different owner's workflow.

The same owner can reuse the ID. Deleting a workflow keeps no record of it, so
its owner can later save a new definition under the same ID, and the
coordinate on the old messages then returns that new definition. The
coordinate names the owner's current workflow with that ID, not the one that
sent the message.

As with `buzz:workflow-owner`, trust the tag only on a message signed by the
relay key that the community advertises. Any author can put the same tag on an
ordinary event.

A client finds no definition, and offers nothing, in these cases:

- the message was sent before the relay added the tag, so it has none;
- the only definition is one that an earlier relay stored under another
  spelling of the UUID, and the owner has not saved the workflow since;
- the relay assigned the workflow's ID instead of taking it from the
  definition's `d`, as it did for workflows saved before it keyed them by
  that UUID.

### Workflow Mentions

A workflow message may carry `["buzz:workflow-mention", <pubkey>]` tags. Each
one names a channel member whom the workflow's owner named in the stored text of
the step, as opposed to text substituted into it when the step ran. The relay adds
a plain `["p", <pubkey>]` for every member that the rendered text mentions, and a
`buzz:workflow-mention` tag only for members that the stored text also names.

A `buzz:workflow-mention` tag is the relay's statement that the message may
direct the named agent on the owner's behalf. An agent acts on a workflow
message only if all of these hold:

- the message is signed by the relay key that the active community advertises;
- a `buzz:workflow-mention` tag names the agent;
- the workflow principal that `buzz:workflow-owner` names passes the receiving
  client's rule for whom the agent accepts work from: its owner, or an agent
  that its owner has attested.

`buzz:workflow-owner` is attribution. It does not by itself authorize anything.
A plain `p` tag on a workflow message notifies the member but does not direct
an agent.

A relay may leave out `buzz:workflow-mention` tags under a policy. The message
still posts with its `p` tags, and an agent that no tag names does not act on
it. A relay's NIP-11 document MUST carry `workflow_agent_mentions`: `"any"`
when every run may carry the tags, or `"owner"` when only runs the workflow's
owner or a timer started, on a definition of only `send_message` and `delay`
steps, carry them; a client MUST treat a missing field as an older relay whose
policy is unknown. For Buzz's owner-only agent mentions, see
[docs/operator-workflow-agent-mentions.md](docs/operator-workflow-agent-mentions.md).

### Sending Messages

```bash
# Send a kind:9 message
nak event -k 9 -c "Hello from NIP-29!" --tag "h=<channel-uuid>" \
  --auth --sec <privkey> ws://localhost:3000

# Subscribe to channel messages
nak req -k 9 --tag "h=<channel-uuid>" --stream \
  --auth --sec <privkey> ws://localhost:3000

# React to a message (#h optional but recommended; channel derived from #e target)
nak event -k 7 -c "+" --tag "h=<channel-uuid>" --tag "e=<message-event-id>" \
  --auth --sec <privkey> ws://localhost:3000

# Subscribe to reactions to channel messages — include #h for live delivery (see note below)
nak req -k 7 --tag "h=<channel-uuid>" --stream \
  --auth --sec <privkey> ws://localhost:3000

# Delete a message (#h optional; #e required; must be self-authored)
nak event -k 5 -c "reason" --tag "h=<channel-uuid>" --tag "e=<message-event-id>" \
  --auth --sec <privkey> ws://localhost:3000

# Create a group
nak event -k 9007 --tag "name=my-channel" --tag "visibility=open" \
  --auth --sec <privkey> ws://localhost:3000

# Search messages (NIP-50)
nak req -k 9 --tag "h=<channel-uuid>" --search "search query" -l 20 \
  --auth --sec <privkey> ws://localhost:3000

# Reply to a message (NIP-10 threading)
nak event -k 9 -c "Reply text" --tag "h=<channel-uuid>" \
  --tag "e=<parent-event-id>;;reply" \
  --auth --sec <privkey> ws://localhost:3000

# Fetch gift-wrapped DMs (NIP-17)
nak req -k 1059 --tag "p=<your-hex-pubkey>" \
  --auth --sec <privkey> ws://localhost:3000
```

> **Note:** The relay derives a reaction's channel from its `#e` target (client `#h` is
> ignored for channel determination). Reactions to channel-scoped events are therefore
> channel-scoped. Live fan-out keeps channel-scoped and global subscriptions strictly
> separate, which means a kinds-only subscription (`{"kinds":[7]}`) receives none of
> those reactions — subscribe with `{"kinds":[7],"#h":["<channel-uuid>"]}` instead.
> `#h` matching works whether or not the signed reaction carries an `h` tag: explicit
> `h` tags are matched directly, and tagless reactions match via their stored channel.

### Tested Clients (Direct)

| Client | Platform | Evidence | Notes |
|--------|----------|:--------:|-------|
| **BuzzTestClient** | Rust (repo) | Automated E2E | Full NIP-29 flow: discovery (39000/39001/39002), kind:9 send/receive, reactions, deletions, h-tag enforcement |
| **E2E nostr interop** | Rust (repo) | Automated E2E | NIP-50 search (3 tests), NIP-10 threads (3 tests), NIP-17 gift wraps (3 tests), DM discovery (1 test) |
| **nak** | CLI | Manual (verified) | kind:9 send/recv, NIP-50 search, NIP-10 thread replies, group discovery |

**Not verified in-repo** (anecdotal / expected based on NIP-29 support):
- **Chachi** (Web/Mobile) — NDK-based; NIP-29 native
- **0xchat** (Mobile) — NIP-29 native

---

## Relay Membership (NIP-43)

When `BUZZ_REQUIRE_RELAY_MEMBERSHIP=true`, or when an operator closes one community with the
membership-policy route (see `docs/admin/README.md`), every authenticated connection to that community is checked against the
`relay_members` table. In today's single-community deployment this is the relay-wide member list; in multi-community mode the same rule is scoped to the host-derived community. Only pubkeys with a row for that community may use that community. The relay owner
is bootstrapped automatically from `RELAY_OWNER_PUBKEY` on startup.

### CLI: Managing Members

Use `buzz-admin` — the operator CLI shipped in the relay image — to manage relay membership.
In a Docker Compose deployment, use `run.sh`:

```bash
# Add a member (accepts bech32 npub or 64-char hex; default role: member)
./run.sh add-member npub1abc...
./run.sh add-member <64-char-hex-pubkey>
./run.sh add-member npub1abc... --role admin

# Remove a member
./run.sh remove-member npub1abc...
./run.sh remove-member npub1abc... --role member   # only removes if role matches

# List all members
./run.sh list-members
```

Or invoke `buzz-admin` directly inside the container:

```bash
docker compose exec relay buzz-admin add-member --pubkey npub1abc...
docker compose exec relay buzz-admin add-member --pubkey npub1abc... --role admin
docker compose exec relay buzz-admin remove-member --pubkey npub1abc...
docker compose exec relay buzz-admin list-members
# Rewrite the kind:13534 member list from the stored members (repairs a missing or stale list)
# Repairs only the community RELAY_URL maps to; on a multi-community relay, run it once per community host
docker compose exec relay buzz-admin republish-members
```

**Exit codes:**

| Code | Meaning |
|------|---------|
| 0 | Success |
| 1 | Validation error (bad pubkey, bad role, usage error) |
| 2 | Not found (remove: member does not exist) |
| 3 | Cannot remove relay owner (use `RELAY_OWNER_PUBKEY` to change owner) |
| 4 | Role mismatch (`--role` check failed) |
| 5 | DB/Redis/internal error |

**Required environment variables for member management:**

| Variable | Notes |
|----------|-------|
| `DATABASE_URL` | Postgres connection string |
| `REDIS_URL` | Redis connection string |
| `BUZZ_RELAY_PRIVATE_KEY` | Hex private key — required to sign kind:13534 events |

### NIP-43 Admin Events (WebSocket)

Relay membership can also be managed over WebSocket using NIP-43 admin events. These require
the sender to be authenticated (NIP-42) as the relay owner or an admin.

| Kind | Action | Required tags |
|------|--------|---------------|
| 9030 | Add member | `["p", "<hex-pubkey>"]`, optional `["role", "member\|admin"]` |
| 9031 | Remove member | `["p", "<hex-pubkey>"]`, optional `["role", "member\|admin"]` |
| 9032 | Change role | `["p", "<hex-pubkey>"]`, `["role", "member\|admin"]` |
| 9033 | Set workspace profile (icon) | `["icon", "<https-url or data:image/* URL>"]` (empty clears) |
| 9034 | Set grant | `["p", "<hex-pubkey>"]`, `["grant", "maintainer", "true\|false"]` (see [Community maintainers](#community-maintainers)) |

Example using `nak`:

```bash
# Add a member (owner or admin must sign)
nak event -k 9030 \
  --tag "p=<target-hex-pubkey>" \
  --tag "role=member" \
  --auth --sec <owner-or-admin-privkey> \
  ws://localhost:3000

# Remove a member
nak event -k 9031 \
  --tag "p=<target-hex-pubkey>" \
  --auth --sec <owner-or-admin-privkey> \
  ws://localhost:3000

# Change a member's role to admin
nak event -k 9032 \
  --tag "p=<target-hex-pubkey>" \
  --tag "role=admin" \
  --auth --sec <owner-or-admin-privkey> \
  ws://localhost:3000
```

After each add/remove/role-change, the relay publishes a kind:13534 membership list event
(relay-signed, NIP-70 protected) that clients can subscribe to:

```bash
# Subscribe to the live membership roster
nak req -k 13534 --auth --sec <privkey> ws://localhost:3000
```

A kind:9033 command similarly makes the relay store the workspace icon (per
community) and serve it in the standard NIP-11 `icon` field of its relay
information document. Clients render it in the workspace rail/switcher; anyone
can read it (`curl -H 'Accept: application/nostr+json' http://localhost:3000`),
but only admins/owners can set it. Full spec:
[docs/nips/NIP-WP.md](docs/nips/NIP-WP.md).

### Known Limitations

1. **CLI intentionally does not emit kind 8000/8001 deltas** — `publish_nip43_delta` is
   in-process-only (no Redis hop), so a sidecar call stores but never pushes. The 13534 list
   snapshot is the authoritative roster and rides Redis to live clients. Do not wire a delta call
   that passes in-process tests and silently no-ops in the deployed `compose exec` path.

2. **The `custom_created_at = max(now, newest_existing_13534 + 1s)` bump defeats same-second
   domination for serial invocations; it does NOT serialize concurrent CLI processes** — two
   near-simultaneous adds can read the same newest timestamp and collide on the bumped second.
   `run.sh` serialization is the guard against parallel adds (e.g. `xargs -P`). When adding
   multiple members in a loop, add `sleep 1` between invocations.

---

## Relay Environment Variables (NIP-29 relevant)

| Variable | Required | Default | Description |
|----------|:--------:|---------|-------------|
| `BUZZ_PUBKEY_ALLOWLIST` | ❌ | `false` | Enable pubkey allowlist for NIP-42 pubkey-only auth |
| `BUZZ_RELAY_PRIVATE_KEY` | ❌ | random | Hex secret key for relay signing (discovery events, system messages) |
| `BUZZ_REQUIRE_AUTH_TOKEN` | ❌ | `false` | Require authenticated NIP-42 for all connections |

---

## Security Notes

### Direct Path
- **Pubkey allowlist is fail-closed.** DB errors deny the connection.
- **API token users bypass the allowlist.** The allowlist only gates pubkey-only NIP-42.
- **kind:9 requires `#h` tag.** Messages without a channel-scoped `#h` tag are rejected.
- **kind:7 derives channel from target.** Reactions look up the target event's channel via `#e`. An `#h` tag is optional. When the target is in a channel and the reaction has `#h` tags, one must be that channel's UUID exactly as the relay writes it (lowercase, hyphenated), or the reaction is refused as if its target were missing. A reaction to a global event is not checked. Reactions to unknown events are rejected (fail-closed).
- **kind:5 derives channel from its `#e` target.** Deletions validate author-match against target events via `#e` tags. An `#h` follows the same rule as on a reaction; a deletion that names its target with an `#a` tag is not checked. Only self-authored events can be deleted (admin deletions use kind:9005).
- **Client-submitted kind:44100/44101 rejected.** Membership notifications can only be signed by the relay keypair.

---

## Troubleshooting

### Direct Path

| Symptom | Cause | Fix |
|---------|-------|-----|
| `auth-required: verification failed` | Pubkey not in allowlist (when enabled), or NIP-42 auth failed | Add pubkey to `pubkey_allowlist` table; verify NIP-42 challenge/response |
| `invalid: channel-scoped events must include an h tag` | kind:9 sent without `#h` tag | Include `--tag "h=<channel-uuid>"` |
| `invalid: reaction target event not found` | Reaction references unknown event | Ensure the target event exists in the relay |
| No discovery events | Channel is private + you're not a member | Join the channel first |

---

## Further Reading

- [nostr-protocol/nips](https://github.com/nostr-protocol/nips) — the upstream NIP specifications (NIP-01, NIP-29, NIP-42, and the other NIPs referenced throughout this guide).
- [`docs/nips/`](docs/nips/) — Buzz's own NIP extension documents.
- [`ARCHITECTURE.md`](ARCHITECTURE.md) — event kinds, wire protocol, and relay internals.

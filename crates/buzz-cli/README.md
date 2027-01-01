# Buzz CLI

Agent-first command-line interface for Buzz relay. JSON in, JSON out.

## Install

```bash
cargo install --path crates/buzz-cli
```

## Authentication

| Env Var | Mode | Use Case |
|---------|------|----------|
| `BUZZ_PRIVATE_KEY` | NIP-98 Schnorr signature | Agents with a keypair |

```bash
# Private key identity (NIP-98 signed requests)
export BUZZ_PRIVATE_KEY="nsec1..."
buzz channels list
```

### Which credentials are used

The CLI uses the first of these that is configured:

1. **An explicit key** (`--private-key` or `BUZZ_PRIVATE_KEY`), with the
   headless NIP-FI settings below when they are set.
2. **The Buzz desktop** (macOS and Linux), through a token it gave this
   process or one saved by `buzz auth desktop pair`. The desktop signs and
   supplies NIP-FI evidence itself; headless NIP-FI settings are ignored, with
   a warning naming them.

With neither, commands fail with an `auth_error`.

### Federated identity (NIP-FI)

A relay that enforces federated identity also needs an identity assertion on
every protected request (`docs/nips/NIP-FI.md`). Give the CLI your NIP-FA
adapter session and it requests one; the adapter mints it
(`docs/nips/NIP-FA.md` §Relay assertion). The CLI caches the assertion for the
process, requests a new one shortly before it expires, and sends it as
`Nostr-Federated-Identity` on HTTP requests and the WebSocket upgrade.

The session is a human sign-in for your own key: the adapter issues
assertions only for the key bound to the signed-in user. It is not an agent
grant, and it cannot authorize an agent key.

```bash
export BUZZ_PRIVATE_KEY="nsec1..."
export BUZZ_FEDERATED_IDENTITY_ADAPTER="https://adapter.example"
export BUZZ_FEDERATED_IDENTITY_TOKEN="..."   # your adapter session token; env only, never a flag
buzz channels list
```

The token goes only to the adapter, never through a redirect, and never into
output. Adapter outages (network errors, 429, 5xx) are retried a bounded number
of times and then fail as a retryable `adapter_error` before anything reaches
the relay; an adapter refusal is an `auth_error` and is not retried. On relays without NIP-FI, leave both unset: nothing changes. An
enforcing relay's `401` without them is an `auth_error` naming both settings.

## Usage

All output is JSON on stdout. Errors are JSON on stderr. Exit codes: 0=ok, 1=user error, 2=network, 3=auth, 4=other, 5=write conflict.

```bash
# Set relay URL (defaults to http://localhost:3000)
export BUZZ_RELAY_URL="https://relay.example.com"

# Messages
buzz messages send --channel <uuid> --content "Hello"
buzz messages send --channel <uuid> --content "Reply" --reply-to <event-id> --broadcast
buzz messages send --channel <uuid> --content - < message.md   # read body from stdin
buzz messages send --channel <uuid> --content "Decision: ship" --from-thread <root-event-id>   # desktop "Send to channel"
buzz messages get --channel <uuid> --limit 20
buzz messages thread --channel <uuid> --event <event-id>
buzz messages thread --link 'buzz://message?channel=<uuid>&id=<event-id>&thread=<root-id>'
buzz messages search --query "architecture"
buzz messages search --author <pubkey|npub|name> --since <unix-ts>
buzz messages search --author <pubkey|npub|name> --before <last created_at> --before-id <last id> --limit 100   # next older page
buzz messages edit --event <event-id> --content "Updated text"
buzz messages delete --event <event-id>
buzz messages report --event <event-id> --reason spam --note "why"   # to moderators only
buzz messages report --pubkey <pubkey> --reason impersonation

# Diffs
buzz messages send-diff --channel <uuid> --diff - --repo https://github.com/org/repo --commit abc123 < diff.patch

# Channels
buzz channels list
buzz channels unread                      # unread counts from your synced read state (read-only)
buzz channels create --name "my-channel" --type stream --visibility open
buzz channels join --channel <uuid>
buzz channels topic --channel <uuid> --topic "New topic"

# Membership authority (NIP-MA; the relay must run with BUZZ_MEMBERSHIP_AUTHORITY_ENABLED)
buzz channels create --name ops --type stream --visibility private --membership-authority <hex>
buzz members publish --channel <uuid> --owner <hex> --member <hex> --valid-until 7d   # as the authority
buzz members publish --channel <uuid> --from-current --remove <hex> --valid-until 7d
buzz members publish --channel <uuid> --from-current --valid-until 7d --hand-off <hex|none>
buzz members publish --channel <uuid> --from-current --valid-until 7d --upgrade <hex>  # an owner gives an ordinary channel one
buzz requests list --channel <uuid>
buzz requests decide --request <event-id> --approve-all   # after a list that carries the change
buzz requests decide --request <event-id> --approve <hex> --decline <hex> --reason "why"

# Reactions
buzz reactions add --event <event-id> --emoji "👍"
buzz reactions get --event <event-id>

# Huddles (read-only)
buzz huddles list --channel <uuid> --active   # huddles with state and start/end times
buzz huddles participants --channel <uuid> --huddle <huddle-id>

# GIFs (requires relay to advertise buzz-gif / KLIPY)
buzz gifs search                              # trending GIFs
buzz gifs search --query "celebration"        # search GIFs
buzz gifs share --slug <slug>                 # report selection to provider Recents
# Paste the `cdn_url` from a search result directly into messages send --content

# Custom emoji in messages
# buzz messages send and buzz messages edit scan outgoing content for :shortcode: patterns and
# automatically attaches NIP-30 ["emoji", shortcode, url] tags from the
# workspace palette — identical to the desktop composer behavior.

# Users & Presence
buzz users get                          # your own profile
buzz users get --pubkey <hex>           # single user
buzz users get --pubkey <hex> --pubkey <hex>  # batch (max 200)
buzz users get --name Honey --owner me  # exact-name lookup in your managed agents
buzz users get --name Alice --include-archived  # --name leaves out archived identities unless asked
# Archived identities (the relay's NIP-IA list, see `buzz agents archived`) carry
# "archived": true; --pubkey lookups always return them. If the list can't be
# read, results are unfiltered and a warning goes to stderr.
# Where the community advertises verified profiles, `users get` adds a "verified"
# object ({username, display_name, full_name?, issuer_label, verified_at}) from a
# kind:30382 signed by the relay's NIP-11 `self` key. Where it is also `searchable`, --name finds verified usernames.
buzz users set-presence --status online
buzz users set-status --text "heads down on the CLI" --emoji "🚀"
buzz users set-status --text "lunch" --emoji "🥪" --expires 1h  # clears itself; also a unix time
buzz users set-status --clear                 # remove your status
buzz users status                       # your visible status: [{pubkey, text, emoji, expires_at, updated_at}]
buzz users status --pubkey <hex|npub|name>  # repeatable, max 100; expired or cleared users are omitted

# DMs
buzz dms open --pubkey <hex>
buzz dms list

# Workflows
buzz workflows list --channel <uuid>
buzz workflows trigger --workflow <uuid>
buzz workflows approve --token <uuid>
buzz workflows approve --token <uuid> --approved false --note "needs revision"

# Forum
buzz messages vote --event <event-id> --direction up

# Canvas
buzz canvas get --channel <uuid>
buzz canvas set --channel <uuid> --content "# Welcome"
# Replace only if <rev> is still the head (from `canvas history --limit 1`);
# a moved head exits 5. `--expected none` creates only when no canvas exists.
buzz canvas set --channel <uuid> --content - --expected <rev>

# Sidebar sections (your own sidebar, synced with Buzz desktop)
buzz sidebar sections create --name "Engineering" --icon "🛠"
buzz sidebar sections move --section "Engineering" --channel <uuid> --channel <uuid>
buzz sidebar sections list

# Sidebar sort modes (alpha or recent per group)
buzz sidebar sort set --group dms --mode recent
buzz sidebar sort set --group "Engineering" --mode recent
buzz sidebar sort reset --group section:<section-id>
buzz sidebar sort list

# Sidebar stars, mutes, and project pins
buzz sidebar stars add --channel <uuid> --channel <uuid>
buzz sidebar mutes remove --channel <uuid>
buzz sidebar projects add --project 30621:<owner-pubkey>:<d-tag>
buzz sidebar stars list

# Agent Memory (NIP-AE)
buzz mem ls
buzz mem get <slug>
buzz mem set <slug> "my-value"
buzz mem patch <slug> --base-hash <hex> < diff.patch  # or --no-base-hash
buzz mem rm <slug>

# Repository protection
buzz repos protect list --id my-repo
buzz repos protect set --id my-repo --ref refs/heads/main --push admin --no-force-push --no-delete
buzz repos protect remove --id my-repo --ref refs/heads/main

# Raw escape hatch: any filter or event, signed with the CLI's own credentials
buzz raw query '{"kinds":[39002],"#p":["<hex pubkey>"]}'
buzz raw publish --kind 1 --tag '["t","example"]' --content 'hello'

# Pipe to jq
buzz channels list | jq '.[].name'
```

`sidebar sections` edits the signing identity's own sidebar. Each command is
one read and one publish, so a multi-channel `move` lands together. `--section`
takes a section id or a unique section name. A repeated command prints
`"message": "unchanged"` and publishes nothing. Concurrent edits from another
CLI run or another client can overwrite each other, and the last publish wins.

`sidebar stars`, `sidebar mutes`, and `sidebar projects` edit the other synced
sidebar lists the same way: one head read and one publish per command, and
`"message": "unchanged"` when nothing changes. `remove` keeps a `false` entry
(as desktop does) so the change syncs; removing an id that is not set changes
nothing. Stars and mutes cap each saved record at 500 entries. They keep
the current edit and drop the oldest entries, preferring cleared flags at
equal timestamps. New changes use milliseconds and untouched entries keep
their original units. A command that cannot keep its own changes fails.
An add also fails if legacy desktop would trim it after merging a full cache.
An edit also repairs an oversized record. Project addresses are
`30621:<owner-pubkey>:<d-tag>`.
Pass the same ids in any case; channel UUIDs and project owners are stored in
lowercase. If the relay reports a newer update (exit 5), run the command again.

`sidebar sort` sets how one sidebar group orders its channels: `alpha` (name,
the default) or `recent` (last message, newest first). `--group` takes
`starred`, `channels`, `forums`, `dms`, `section:<id>` (an exact live id), or a
section name (or bare id). A fixed group name wins over a section with the same name. `sort list`
prints `{"default": "alpha", "groups": {<key>: <mode>}}` with only the groups
that have a mode set. `sort reset` writes a `null` register that returns the
group to the default; resetting a group with no register changes nothing. A
write is one sort-head read and one publish; a section name also reads your
sections. Desktop keeps a deleted section's `section:<id>` mode, and so does the
CLI: it still shows in `sort list`, `sort set` refuses it, and `sort reset
--group section:<id>` clears it. The sidebar keeps at most 104 sort modes
(stale keys count), and a command that would pass that fails.

`protect set` replaces every existing rule for the exact ref pattern. Any
constraint omitted from the command is removed. `protect list` reports malformed
stored rules in `validation_error` so an owner can remove and repair them.

## Commands

`buzz --help` prints this whole surface as an indented tree — every group with
its subcommands and their descriptions — so there is no need to run `--help`
once per group to find a command. `buzz -h` keeps the short group-level
summary, and `buzz <group> <subcommand> --help` has the flags and examples.
The table below mirrors that tree for readers who are not at a terminal.

| Group | Subcommand | Description |
|-------|-----------|-------------|
| `messages` | `send` | Send a message to a channel |
| | `send-diff` | Send a code diff with metadata |
| | `edit` | Edit a message you sent |
| | `delete` | Delete a message |
| | `report` | Report a message or user to community moderators (NIP-56); reasons: `illegal`, `nudity`, `malware`, `spam`, `impersonation`, `profanity`, `other` |
| | `get` | List messages in a channel |
| | `thread` | Get a message thread |
| | `search` | Full-text search, filterable by author |
| | `vote` | Vote on a forum post |
| `channels` | `list` | List channels |
| | `get` | Get channel details |
| | `unread` | Unread counts per channel (read-only) |
| | `create` | Create a channel |
| | `update` | Update channel name/description |
| | `topic` | Set channel topic |
| | `purpose` | Set channel purpose |
| | `join` | Join a channel |
| | `leave` | Leave a channel |
| | `archive` | Archive a channel |
| | `unarchive` | Unarchive a channel |
| | `delete` | Delete a channel |
| | `members` | List channel members |
| | `add-member` | Add a member |
| | `remove-member` | Remove a member |
| `members` | `publish` | Sign and publish a channel's whole member list as its membership authority (NIP-MA); `--hand-off <key\|none>` hands it on, `--upgrade <key>` gives an ordinary channel one |
| `requests` | `list` | List a channel's pending membership requests (kinds 9000, 9001, 9021, 9022) |
| | `decide` | Approve or decline a pending request as the channel's membership authority (kind 9023) |
| `canvas` | `get` | Get channel canvas |
| | `set` | Set channel canvas |
| `sidebar` | `sections list` | List your sections and their channels |
| | `sections create` | Create a section at the end of your sidebar |
| | `sections update` | Rename a section or change its icon |
| | `sections delete` | Delete a section |
| | `sections reorder` | Put sections in order |
| | `sections move` | Move one or more channels into a section |
| | `sections unassign` | Return channels to the default channel list |
| | `sort list` | List the groups with a sort mode |
| | `sort set` | Sort a group by `alpha` or `recent` |
| | `sort reset` | Return a group to the default sort |
| | `stars list` / `add` / `remove` | List, star, or unstar channels |
| | `mutes list` / `add` / `remove` | List, mute, or unmute channels |
| | `projects list` / `add` / `remove` | List, pin, or unpin sidebar projects |
| `reactions` | `add` | React to a message |
| | `remove` | Remove a reaction |
| | `get` | List reactions |
| `huddles` | `list` | List a channel's huddles (read-only) |
| | `participants` | Show who is in a huddle (read-only) |
| `gifs` | `search` | Search or browse trending GIFs (requires relay buzz-gif support) |
| | `share` | Report a selected GIF to the provider's Recents |
| `dms` | `list` | List DM conversations |
| | `open` | Open a DM (1–8 pubkeys) |
| | `add-member` | Add member to DM group |
| `users` | `get` | Get user profile(s) |
| | `set-profile` | Update your profile |
| | `presence` | Get presence status |
| | `set-presence` | Set presence status |
| | `set-status` | Set or clear your NIP-38 profile status; `--expires` takes a unix time or `30m`/`2h`/`1d`/`1w` |
| | `status` | Read NIP-38 statuses (default: yours); expired or cleared are omitted |
| `agents` | `archive` | Archive an identity (NIP-IA kind 9035) |
| | `unarchive` | Unarchive an identity (kind 9036) |
| | `archived` | Read the relay's verified archive snapshot |
| | `delete-record` | Delete your record for an agent (kind 30177) from the relay |
| `workflows` | `list` | List workflows |
| | `get` | Get workflow definition |
| | `create` | Create a workflow |
| | `update` | Update a workflow |
| | `delete` | Delete a workflow |
| | `trigger` | Trigger a workflow |
| | `runs` | Get workflow run history |
| | `approve` | Approve/deny a workflow step |
| `feed` | `get` | Get your activity feed |
| `social` | `publish` | Publish a NIP-01 note |
| | `set-contacts` | Set NIP-02 contact list |
| | `event` | Get a Nostr event |
| | `notes` | Get notes for a user |
| | `contacts` | Get NIP-02 contact list |
| `repos` | `create` | Announce a git repository (NIP-34) |
| | `get` | Get a repository announcement |
| | `list` | List repository announcements |
| | `default-branch get/set` | Read or select an existing default branch (requires relay support) |
| | `protect list` | List branch and tag protection rules |
| | `protect set` | Create or replace a protection rule |
| | `protect remove` | Remove a protection rule |
| `raw` | `query` | Run one Nostr filter or an array of filters (POST /query); prints the relay's JSON response |
| | `publish` | Build, sign, and publish any event from `--kind`/`--tag`/`--content` or `--event-json` |
| `upload` | `file` | Upload a file to the Blossom store |
| `pack` | `validate` | Validate a persona pack (local, no relay) |
| | `inspect` | Inspect a persona pack (local, no relay) |
| `mem` | `ls` | List non-tombstoned memories |
| | `get` | Print memory value to stdout |
| | `hash` | Print SHA-256 hex of memory value |
| | `set` | Write a memory value (use `-` for stdin) |
| | `patch` | Apply unified diff to memory value |
| | `rm` | Publish a tombstone to delete memory |

In a channel with a membership authority, one key signs the member list
(`docs/nips/NIP-MA.md`). `channels create --membership-authority <key>` checks
the relay's NIP-11 for `buzz-membership-authority` first, and after the create
checks that the channel's kind:39000 names the key; a relay that created an
ordinary channel, or a kind:39000 the creator can't read, fails the command.
The channel starts with no members, its creator included, until the authority
publishes a list.

`members publish` always sends the whole list. It reads the channel type,
creator and community from the channel's kind:39000, which the authority can
always read, else from the channel's newest list (the creator of a private
channel reads its kind:39000 only until the authority's first list). An
upgrade copies the community from the ordinary channel's kind:39000, or from
the relay's NIP-11 when an older relay leaves the tag off. `--type`,
`--creator` and `--community` override them. It dates the list one second
after the channel's newest list when that is later than now. When the signer
created the channel, the list also names the signer as the authority, which
the spec requires of a creator-authority. `--valid-until` (a unix time or a
duration such as `7d`) is how long a reader outside the relay may rely on the
list: republish before it runs out. `--from-current` builds on the channel's
current list (the one list the relay serves per channel to a read that names no
author) only when that list leaves this identity the channel's authority: the
`membership_authority` tag's key when it has one, else its signer, read as the
relay reads it. So it builds on a list this identity signed without the tag or
naming itself, and on the list the previous authority (or, for an upgrade, the
creator) signed that names this identity, which is the current list until this
identity publishes. It refuses this identity's own list that handed the channel
to another key (the roster is no longer this identity's) and one that names
`none`, and asks for the members to be named.
An upgrade (`--upgrade`) has no authority's own list to renew: with
`--from-current` it is built from the channel's current kind:39002, the one list
the relay serves per channel to a read that names no author, read from the
writer and whoever signed it, so the members added or removed since are in it.
A channel with no current list is an error.

In these channels `channels join`, `channels add-member`, `channels
remove-member` and `channels leave` are stored as requests: the relay answers
`accepted: true` with a message that starts with `pending:` and the id of the
stored request. `requests list` shows the pending ones. It reads the channel's
authority and then its requests, newest first, both from the writer
(`consistency: strong`), authority first, so a page from a replica that predates
an upgrade is never paired with the authority the upgrade set. Settled requests
(the authority's own included) take page room before they are filtered out, so
it pages back by `until` (events at the boundary second are deduplicated by id)
until it has `--limit` pending rows (default and most 500) or the channel has no
more, up to 20 pages of 500. It always prints one object,
`{"complete": bool, "events_read": n, "message"?, "pages_read": n, "reason"?: "page_cap"|"same_second", "requests": [...]}`,
(printed with its keys in that, alphabetical, order),
the same keys whether or not the read finished (`reason` and `message` only
when it did not). A read that stops short of the channel's oldest request, at
the page cap or at a page of requests all in one second, is `complete: false`,
with a `{"warning":"requests_incomplete",...}` line on stderr as well: older
pending requests may exist. The channel's current
authority is answered by the relay with the requests still pending and the ones
it wrote itself, whether it is a member or not and whatever the channel's
history: the CLI lists what that answer holds that no decision names
(`pending_confirmed: true`), and infers nothing from the lists it can see. A
request the authority made itself is never confirmed: the relay serves it its
own requests whether or not they are still pending (an add it made before it
upgraded the channel to itself was applied then), and nothing in the answer says
which, so a decision on one may be refused. Any other reader gets a best effort (`pending_confirmed: false`, with a note on
stderr): it reads the channel's requests as events, and lists those no decision
it can read names. Decisions are looked up by the request ids that were listed,
not as the latest few, for every request, the caller's own included, and a key
the relay admits only as the authority (it reads the decisions it signed) lists
its requests all the same.
For a kind:9000 each person's requested role is `target_roles`: the `p` tag's
third element, else the event's `role`. A bulk `channels add-member` that the
relay stores as a request reports the request id of each chunk under `pending`
(the id the relay answers with, `pending: <id>`, which for a resend of a request
still pending is the earlier request's) and does not claim anyone was added. A request whose decision an operator took down
lists as pending again. `requests decide` gives every person a request names a
verdict, and an approval cites the authority's newest list for the channel
(or `--list`), so publish the list that carries the change first. Both
commands refuse a channel that names no authority, and `decide` refuses
anyone but the authority.

`raw query` takes one filter object or an array of filters (`-` reads stdin) and
prints the relay's JSON response as-is: usually the matching events, signatures
included, though some filters (read-state snapshots, for example) return an
object. Each response is bounded by the relay, so pass your own `limit`. The CLI
checks only the shape (JSON objects; a malformed one exits 1); the relay checks
the fields, and its rejection exits 2 as a relay error.

`raw publish` signs with the CLI's identity and attaches its NIP-OA auth tag.
A refusal by the relay (`accepted:false`) exits 2 with the event id and message.
Replaceable (0, 3, 10000 to 19999) and addressable (30000 to 39999) kinds
replace the whole stored event, with no read-merge-write: `--kind 0` drops
profile fields you leave out, and `--kind 3` replaces the full follow list, so
prefer the dedicated commands (`users set-profile`, `social`) for those. `--tag` is a JSON array of strings and may be
repeated; `--event-json` takes an unsigned `{kind, content, tags, created_at}`
template and rejects any other field. An `auth` tag in the input is refused.
Ephemeral kinds (20000 to 29999) are sent over the WebSocket, except the NIP-43
leave request (28936), which goes over HTTP. Gift wraps (kind 1059) are refused:
they need NIP-59 signing with a throwaway key. `raw publish` also cannot
attach an owner attestation; use `agents archive` and `agents unarchive` for the
identity archive requests (kinds 9035 and 9036) that need one. The attached auth
tag also travels on artifact revisions (kind 45010), where the relay checks its
`kind=` conditions against the revision, so a credential scoped to other kinds
gets `artifact auth kind mismatch`.

## Operator commands

`buzz operator` signs relay operator calls with the CLI's key (`--private-key`,
`BUZZ_PRIVATE_KEY`, or the desktop signer). The desktop signer signs only for
its bound relay origin, so a separate admin host needs an explicit operator key. Each call is one NIP-98 request
with no automatic retry. `--origin` (or `BUZZ_OPERATOR_ORIGIN`) is the base
origin, without a path; `--api` picks which API to call:

- `--api operator` (default): the relay's `RELAY_OPERATOR_API_ORIGIN`. Policy
  reads need this one.
- `--api admin`: the relay's `BUZZ_ADMIN_HOST`. Backfill controls need this
  one.

`backfill list|show <id>|pause|resume|retry|validate <id> [--request-id <uuid>]`
calls `/api/admin/v1/backfills` directly (see `docs/data-backfills.md`).
On the operator API, `nip-fi-policy status --operation-id <uuid>` (or
`--community-id <uuid> --host <host>`) and `membership-policy status
--community-id <uuid> --host <host>` are signed reads of
`/operator/communities/{nip-fi,membership}-policy`. An operation read exits 0
for `applied`, 10 `pending`, 11 `superseded`, 12 `unavailable`.

```sh
buzz operator --origin https://operator.example.org \
  nip-fi-policy status --community-id <uuid> --host team.example.org
buzz operator --api admin --origin https://admin.example.org backfill list
```

## Huddles

`huddles list` and `huddles participants` rebuild huddle state from the relay-signed lifecycle
events (kinds 48100–48103) with the same rules as the desktop app. They never join, start, or end
a huddle. Each scans at most 5000 newest events of the channel. If older events may be missing,
`complete` is `false` and `truncated` is `true`. A huddle with no end event is `active`, then
`stale` once its start is over an hour old; desktop shows `stale` as ended. The relay's liveness
snapshots are not served over HTTP, so `liveness_checked` is always `false`.
Rosters come from the relay's join and leave events only. Desktop's roster view also lists the
creator from the start event; the CLI lists the creator once the relay records their join.

## Architecture

```
buzz <group> <subcommand> [flags]
    │
    ├─ main.rs ──▶ commands/*.rs ──▶ client.rs ──▶ Buzz Relay REST API
    │  (clap)       (handlers)       (reqwest)
    │
    ├─ credentials.rs        (identity, signer, NIP-FI evidence; every request
    │                         is authorized through client.rs `authorize`)
    ├─ federated_identity.rs (NIP-FA adapter session → NIP-FI assertion)
    ├─ validate.rs   (UUID, hex, content size, percent-encode)
    └─ error.rs      (CliError → JSON stderr + exit code)

stdout: raw relay JSON
stderr: {"error": "category", "message": "detail"}
exit:   0=ok  1=user  2=network  3=auth  4=other  5=write conflict
```


### Default branch

After deploying relay support, select an existing published branch without
renaming or deleting any branch:

```bash
buzz repos default-branch get --owner <owner-hex> --id my-repo
buzz repos default-branch set --owner <owner-hex> --id my-repo --branch main
# For an explicitly reviewed version, use the manifest digest returned by get:
buzz repos default-branch set --owner <owner-hex> --id my-repo --branch main \
  --expected-manifest <manifest-digest>
```

`--owner` defaults to the signing identity, not an agent's attested human owner.
`set` without `--expected-manifest` reads the current version first. Success
returns `branch`, `head`, `manifest` and `changed`; `get` omits `changed`.
A stale version returns conflict (exit 5). Ambiguous write failures return
`delivery_unknown` with `retryable:false` and the original digest: **read before
retrying**, and do not blindly re-run against a newly fetched version.

To run `set`, the signer needs admin-level authority in the repository's bound
channel. An agent can use a live stored `manage` grant from its recorded owner,
whose current role in that channel must also be admin or higher. See the
[protocol and authorization contract](../../docs/git-on-object-storage.md#default-branch-management).

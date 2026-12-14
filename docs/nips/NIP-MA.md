NIP-MA
======

Membership Authority
--------------------

`draft` `optional` `relay`

**Depends on**: NIP-01, NIP-09 (deletion), NIP-11, NIP-29 (relay-based
groups). Interacts with [NIP-CL](NIP-CL.md) (channel identity and the
canonical roster).

This NIP lets a channel name a **membership authority**: one key that signs
the channel's member list. The relay still stores the list and still enforces
access on its own server. What changes is who writes it. In an ordinary
NIP-29 channel the relay decides who's a member and signs the result, so
anyone who reads that list is trusting the relay. In a channel with a
membership authority, the relay can't add or remove anyone on its own, and a
reader can check the authority's signature without trusting the relay at all.

This is opt-in, per channel. Most channels should keep working the way they
do today.

## Why

Buzz assumes a relay operator might be hostile. People should be able to
bring their own agents and tools to a relay without handing it control over
them.

Membership is where that breaks down. Today the relay's kind:39002 is the
answer to "who's in this channel?" ([NIP-CL](NIP-CL.md) calls it the
canonical roster). That's fine for reading and posting, which the relay
enforces anyway. It's not fine for anything that grants authority *outside*
the relay. If an agent answers whoever is in some channel, whoever controls
the relay decides whom the agent obeys.

Rebuilding the list from the signed requests that changed it (kinds 9000
and 9001) stops working once more than one key can change it. An admin
demoted at 3pm can still sign an add dated 2pm, because an event's author
picks its `created_at`. With one key signing the whole list, there's nobody
else whose signature can be backdated, and the newest list that key signed
is the list.

## Kinds

| Kind | Name | Signer | Change |
|------|------|--------|--------|
| `9007` | Create group | creator | Gains `membership_authority` and `community` tags. The relay keeps it. |
| `39000` | Group metadata | relay | Gains `membership_authority` and `community` tags |
| `39002` | Group members | **authority** | Signed by the authority instead of the relay |
| NIP-11 | Relay information | relay | Gains `buzz-membership-authority` in `supported_extensions` and a top-level `community_id` |
| `9000`, `9001`, `9021`, `9022` | Put user, remove user, join, leave | requester | Stored as requests, not applied |
| `9023` | Request decision | authority | New: approves or declines a pending request |

`9023` is a placeholder number until this NIP is accepted.

## Scope

A membership authority can be named on a stream, forum or group channel.
DMs, solo chats and system channels can't have one. Roles are the five Buzz
already uses: `owner`, `admin`, `member`, `guest` and `bot`. The usual
limits by channel type (a group stays people-only) are part of the contract
the authority SHOULD keep (see [What the authority
promises](#what-the-authority-promises)).

## Naming the authority

A channel gets a membership authority when it's created, and only then. The
kind:9007 carries one tag:

```jsonc
["membership_authority", "<authority pubkey, hex>"]
```

A kind:9007 that names a membership authority MUST also carry
`["community", "<community UUID>"]`, so the creator's signature covers which
community the channel is in. Any other kind:9007 MAY carry it. The relay
rejects a 9007 whose `community` isn't the one it's being created in, and a
9007 with `membership_authority` but no `community`. A 9007 with neither tag
is created as it is today.

A client learns the community UUID from the relay's NIP-11 document, which
a relay that supports this NIP serves for each community host:

```jsonc
{
  "supported_extensions": ["buzz-membership-authority"],
  "community_id": "<community UUID>"
}
```

It's the same value Buzz already serves as `read_state_snapshot.community_id`
([NIP-RS](NIP-RS.md)), lifted to the top level so that this NIP doesn't depend
on another extension being enabled.

- The value is a 64-character lowercase hex key. A creator who wants to be
  the authority puts its own key there.
- The authority can't change for the life of the channel. To change
  authorities, create a new channel.
- A kind:9002 that carries `membership_authority` MUST be rejected.

The relay repeats the tag on the channel's kind:39000, along with the
community the channel belongs to:

```jsonc
{
  "kind": 39000,
  "tags": [
    ["d", "<channel id>"],
    ["name", "..."],
    ["membership_authority", "<authority pubkey>"],
    ["community", "<community UUID>"]
    // ...the usual group metadata tags
  ]
}
```

Kind:39000 is relay-signed, so it's for discovery only.

### The creation event

For **every** channel, whether or not it has a `membership_authority` tag,
a relay that supports this NIP MUST keep the original creator-signed
kind:9007 and serve it to anyone who can read the channel, with
`{"kinds":[9007],"#h":["<channel id>"]}`.

That's what lets a reader check the creator's choice without trusting the
relay. The reader verifies the event's signature, checks that it has exactly
one `h`, at most one `community` and at most one `membership_authority`, and
checks that its `h` is the channel id, its `community` is the community it
expects, and its author is the creator it expects. The 9007's
`membership_authority` tag, or the lack of one, is then the creator's own
statement. A channel id can repeat across communities, so a 9007 with no
`community` tag (one created before this NIP), or one that fails any of
these checks, proves nothing either way. Without this, a relay could strip
the tag from 39000 and pass an authority channel off as an ordinary one.

This doesn't replace pinning (see [Readers](#readers)). It's how a reader
confirms what it pinned, or notices that a relay is misrepresenting a
channel.

## The member list

The authority publishes the channel's kind:39002. The relay never publishes
one for this channel.

```jsonc
{
  "kind": 39002,
  "pubkey": "<authority pubkey>",
  "created_at": 1769990000,
  "content": "",
  "tags": [
    ["d", "<channel id>"],
    ["t", "<channel type>"],
    ["P", "<creator pubkey>"],
    ["community", "<community UUID>"],
    ["valid_until", "1770076400"],
    ["p", "<member pubkey>", "owner"],
    ["p", "<member pubkey>", "admin"],
    ["p", "<member pubkey>", "member"]
  ]
}
```

- `d` is the channel id.
- `t` (the channel type) and `P` (the creator) are the
  [NIP-CL](NIP-CL.md) identity tags, with the same values, so NIP-CL's
  discovery filters keep working. Label `t` tags are left off, because
  labels change without the authority.
- `community` is the UUID of the channel's community, the value
  [NIP-GG](NIP-GG.md)'s `community` tag carries. It keeps a list from being
  replayed into another community.
- `valid_until` is how long a reader outside the relay may rely on the list
  (see [Freshness](#freshness)).
- Each `p` tag is one member, with a required role, following NIP-29's
  convention of putting roles after the pubkey. A key appears at most once.
  Roles come only from the list, never from channel settings like
  `join_role`, so every reader gets the same answer from the same bytes.
- The list names at least one `owner`. Owners and admins keep their usual
  powers over channel settings (kind:9002), and an owner can still delete
  the channel (kind:9008). Ownership moves only when the authority publishes
  a list that moves it.
- Every list is the whole list. There are no diffs.

Kind:39002 is addressable by signer, kind and `d`, so the authority's list
and any list the relay signs can never replace each other.

### What the authority promises

When there's no membership authority, the relay decides membership, and the
channel's rules are the contract it enforces: the roles its type allows
(a group stays people-only), and each agent's `channel_add_policy`. When
there is one, the authority takes the relay's place, so it SHOULD keep that
same contract for every addition and role change it publishes. As today,
any agent may ask for itself (its own kind:9021, or a kind:9000 naming
itself), whatever its policy. Otherwise:

- an `anyone` agent may be listed freely;
- an `owner_only` agent only when its owner asked for it;
- a `nobody` agent never;
- a role only where the channel type allows it.

Removals aren't limited by any of these.

The authority still has the final say. It may choose membership that breaks
the contract, and the relay applies it anyway: that's what being the
authority means. Nothing can enforce the contract, just as nothing can
enforce that a relay behaves.
An agent that doesn't want to rely on either decides for itself whom it
answers (see [Agent harnesses](#agent-harnesses)).

### What the relay does with it

The relay respects whatever the authority's list says.

A relay MUST accept a kind:39002 for a channel with a membership authority
when the list is [well-formed](#reader-algorithm), is signed by the
channel's authority, matches the channel's `d`, `t`, `P` and `community`,
is newer than every list it has accepted for the channel (by NIP-01's
ordering), and is no more than 10 minutes ahead of its clock. It MUST
reject every other kind:39002 for the channel.

When it accepts one, the relay makes the channel's membership exactly the
list, as if it had applied the adds, role changes and removals one at a
time. People the list drops are removed the way kind:9001 removes them, so
their history stays. The same notices fire as for those individual changes,
and none fire when a request is only stored. Everything the relay says
about membership (access checks, the kind:39001 admins it derives, NIP-CL's
`#p` channel lists and compact membership modes) follows the list.

Nothing else changes membership in these channels. The relay doesn't
auto-join anyone into one (a default channel can't have a membership
authority, and a 9002 that would make one a default is rejected), and
moderation can't remove someone from the channel. The community's bans and
admission rules decide who can connect to the relay at all, which is a
different question from who's in the channel. Someone on the list whom the
community has banned is still on the list; they just can't connect. A relay
MUST refuse any moderation action that would remove a channel member
directly (for example, a kick from report resolution) for these channels,
and MUST NOT turn it into a community ban on its own. Removing someone from
the channel goes through the authority. A community ban is its own action,
taken by whoever is allowed to ban.

Until the authority publishes its first list, the channel has no members.

The authority doesn't need to be a channel member. It still has to be
allowed on the relay (NIP-42 and the community's admission rules). It may
publish lists and decisions for the channel and read its pending requests,
and nothing else unless its own list makes it a member.

### Who can read the list

In an open channel, anyone in the community can read the list. In a private
channel, members, the authority, anyone the current list names, and anyone
the current list removed from the one before it can read it. A reader
outside the relay can get it from anywhere: the signature is what matters,
not where it came from.

### Archive and deletion

- The current list can't be deleted, and neither can a channel's kind:9007.
  The relay rejects a kind:5 or kind:9005 that targets either, including
  one from the event's own author.
- While a channel is archived, the relay stores no new requests and accepts
  no decisions. It still accepts any list from the authority, so the
  authority can always remove someone, or name a new owner who can
  unarchive the channel.
- When a channel is deleted, its pending requests go with it, and the relay
  stops serving its list.

An off-relay reader can't see either of these. To revoke access for those
readers, the authority publishes a list without the people it's removing,
or stops republishing and lets the current list run out.

## Requests

Members keep using the ordinary NIP-29 events. In a channel with a
membership authority the relay **stores them as requests and doesn't apply
them**.

| Event | Today | With a membership authority |
|-------|-------|-----------------------------|
| `9021` join | Applied | Stored as pending |
| `9000` put user | Applied | Stored as pending |
| `9001` remove user | Applied | Stored as pending |
| `9022` leave | Applied | Stored as pending |

The relay applies the checks it would apply to the same event in any channel
(for example, `admin_adds` still limits who can send a kind:9000), and
rejects a request that fails them. In particular, a private channel still
takes no kind:9021, so the way into a private authority channel is a
kind:9000 from a member, or the authority adding someone on its own. A
request that passes is stored, and the relay answers `OK` true with a
message that starts with `pending:`. A client MUST read that as "stored",
not "applied". A relay MAY cap how many pending requests one key has in a
channel, and reject more with `rate-limited:`.

A role in a kind:9000 is what the requester asked for. The role the person
gets is whatever the authority's list says. So approving a kind:9000 that
asks to change someone's role says only that they're still on the list; it
says nothing about the role.

Leaving is a request too. The list might mirror an outside source, such as
a company directory, and a self-leave the authority never saw would make
the two disagree.

Requests are readable like any other event in the channel. The requester
can always read their own.

A request stays pending until the authority decides it (kind:9023) or the
requester withdraws it with a NIP-09 kind:5. Nobody else can remove one:
the relay refuses a kind:9005 that targets a pending request. The relay
keeps a request, and its decision, for as long as it keeps the channel.

The authority can also change the list without any request.

### Decision

```jsonc
{
  "kind": 9023,
  "pubkey": "<authority pubkey>",
  "content": "<optional reason>",
  "tags": [
    ["h", "<channel id>"],
    ["e", "<request event id>", "", "request"],
    ["e", "<list event id>", "", "list"],
    ["p", "<target pubkey>", "approved"],
    ["p", "<target pubkey>", "declined"]
  ]
}
```

- The `request` `e` names one pending request.
- There's one `p` for each target, each `approved` or `declined`. For a
  kind:9021 or kind:9022 the target is the request's author. For a
  kind:9000 or kind:9001, the targets are the people it names. A decision
  settles the whole request.
- The `list` `e` names the list that carries the approved changes. It's
  required when anything is approved, and omitted when everything is
  declined.

A relay MUST reject a kind:9023 that isn't signed by the channel's
authority, whose `request` doesn't name a pending request in the channel,
or whose `p` tags don't match the request's targets. When anything is
approved, it MUST also reject one whose `list` isn't a list it accepted for
the channel **after it stored the request**, or where that list or the
current one doesn't carry every approved change: an added or joining person
on the list at any role, a removed or leaving person off it. The relay
keeps the id and membership of the current list and of every list accepted
since its oldest pending request was stored, so it can check a cited list
after a newer one replaces it. It can discard older ones. Checking the
current list and storing the decision happen as one atomic step, so a list
accepted in between can't slip past the check.

So a list published before the request can't settle it, and a renewal
published after the approving list doesn't break the decision. But an
approval can't land after the change was undone: someone removed again
before the decision can't be told they joined. A later list can still undo
an approved change, and the current list is always the answer to who's in.

The requester and every target can always read a decision that names them,
even after it removes them from a private channel.

## When changes take effect

- **On the relay:** when it accepts the list. A kick or approved leave
  takes effect then, not when the request was sent.
- **Off the relay:** when the reader sees the newer list, or when the old
  list's `valid_until` passes, whichever comes first.

## Readers

A reader that grants something outside the relay follows these rules:

1. **Pin the list.** Know the authority's key, the channel id and the
   community from somewhere the relay doesn't control, such as the
   configuration of the thing being protected. The creation event can
   confirm a pin, but not replace one.
2. Follow the [reader algorithm](#reader-algorithm).
3. Remember the newest valid list it has seen, durably, and never go back
   to an older one. This only protects a reader after first contact.
   Freshness covers the rest.

A signature proves the authority wrote a list. It doesn't prove the list is
current, and it doesn't change who controls access on the relay.

Against a hostile relay, a reader that does this gets:

- The relay **can't** add anyone or change a role, because it can't sign as
  the authority.
- It **can't** roll the list back for a reader that remembers.
- It **can** withhold a newer list, until the one the reader has runs out.

### Freshness

A hostile relay can always withhold a newer list. So a list carries
`["valid_until", "<unix seconds>"]`, and the authority republishes before
then, changed or not. (This isn't NIP-40's `expiration`, because a relay
drops an expired event, and the relay should keep enforcing this one.)

How long to set it is the authority's call: it's the longest a removed
member can keep off-relay access if the relay hides their removal. The
relay keeps enforcing a list past its `valid_until` until a newer one
arrives.

### Reader algorithm

Given the pinned authority `A`, channel `C`, community `G` (and, if it
knows them, the channel type and creator, which `t` and `P` must then
equal), and the
newest valid list it remembers (`H`, if any), a reader handles each
kind:39002 it sees like this:

1. **Malformed lists are ignored.** A list is malformed unless it's signed
   by `A`, has exactly one `d` equal to `C`, one `community` equal to `G`,
   exactly one `t` whose value is `stream`, `forum` or `group`, exactly one
   `P` holding a 64-character lowercase hex key, at most one `valid_until`
   holding a decimal integer,
   and `p` tags each with a 64-character lowercase hex key and one of the
   five roles, no key twice, and at least one `owner`. A malformed list
   doesn't count toward `H`.
2. **Lists from the future wait.** A list more than 10 minutes ahead of the
   reader's clock is set aside and checked again later.
3. **Older lists are ignored.** A list that isn't newer than `H` by NIP-01's
   ordering (later `created_at`, or the same `created_at` and a lower `id`)
   changes nothing.
4. Otherwise the list becomes `H`.

Then, to decide whether `H` grants anything:

5. **No list, nothing granted.**
6. **No `valid_until`, nothing granted.**
7. **Past `valid_until`, nothing granted.** The reader never falls back to
   an older list.
8. Otherwise, a key is a member at the role `H` gives it.

A list the relay never saw, or rejected, can still be `H`.

### Examples

`A` is the authority, `C` the channel, `G` the community, now is `T`.

| # | Reader holds | Sees | Result |
|---|-------------|------|--------|
| 1 | nothing | list from `A`, `created_at` T−60, `valid_until` T+3600 | becomes `H`, grants |
| 2 | `H` at T−60 | list from `A` at T−120 | ignored (older) |
| 3 | `H` at T−60, id `0b…` | list from `A` at T−60, id `0a…` | becomes `H` (same time, lower id) |
| 4 | `H` at T−60, id `0a…` | list from `A` at T−60, id `0b…` | ignored |
| 5 | nothing | list signed by anyone other than `A` | ignored (malformed) |
| 6 | nothing | list from `A` with `community` ≠ `G` | ignored (malformed) |
| 7 | nothing | list from `A` naming one key twice | ignored (malformed) |
| 8 | nothing | list from `A` with no `owner` | ignored (malformed) |
| 9 | nothing | list from `A` with a role `superuser` | ignored (malformed) |
| 9a | nothing | list from `A` with a bare `["t"]` or two `P` tags | ignored (malformed) |
| 9b | knows the type is `group` | list from `A` with `t` = `stream` | ignored (malformed) |
| 10 | nothing | list from `A` at T+3600 | set aside until within 10 minutes |
| 11 | nothing | list from `A`, no `valid_until` | becomes `H`, grants nothing |
| 12 | `H` with `valid_until` T−1 | nothing newer | grants nothing |
| 13 | `H` with `valid_until` T−1 | older list with `valid_until` T+3600 | ignored, still grants nothing |
| 14 | `H` granting key `K` | newer list from `A` without `K` | becomes `H`, `K` no longer a member |

## Agent harnesses

A harness MAY decide whom an agent answers from the relay's ordinary
channel membership. If it does, it MUST make clear to the agent's owner
that whoever runs the relay can then give anyone full control of the
agents that answer there.

A harness that wants control the relay can't grant uses a membership
authority and follows [Readers](#readers).

## One signer, on purpose

Only the authority signs member lists. Admins can ask for changes but never
sign the list, and that's what keeps backdating off the table. If several
people need to approve changes, the authority should be a service that acts
on their requests, not several people sharing a key.

The cost is that nothing changes until the authority acts. That's easy for a
service and hard for a person who's offline, and it's a big part of why
this is opt-in.

## Relation to NIP-CL

NIP-CL says a client relying on channel-state tags MUST check that the
relay's key signed the event. For a channel with a membership authority,
the kind:39002 is the exception: the client checks the authority's
signature instead. A relay-signed membership answer (such as NIP-CL's
compact membership modes) can still find a channel, but a reader that
grants anything outside the relay uses the list from [Readers](#readers).

## Support

A relay that supports this NIP lists `buzz-membership-authority` in its
NIP-11 `supported_extensions`.

A relay that doesn't will most likely ignore the tag and create an ordinary
channel. Before creating one, a client checks NIP-11 for the extension.
After creating it, it checks that the returned kind:39000 carries
`membership_authority`. If it doesn't, the channel isn't protected, and the
client treats that as a failure.

## Open questions

- **Large channels.** The whole list lives in one event, and a few thousand
  members makes an event of hundreds of kilobytes. Big channels would need
  the list split across events, or a cap.
- **Changing authorities.** Not allowed here. Key rotation will eventually
  want something better than a new channel.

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
it. What changes is who writes it. In an ordinary NIP-29 channel the relay
decides who's a member and signs the result, so anyone who reads that list is
trusting the relay. In a channel with a membership authority, the relay can't
add or remove anyone on its own, and a reader can check the authority's
signature without trusting the relay at all.

This is opt-in, per channel, and meant for the channels that need it. Most
channels should keep working the way they do today.

## Why

Buzz assumes a relay operator might be hostile. Anyone can run a relay, and
people should be able to bring their own agents and tools to one without
handing it control over them.

Membership is where that breaks down. Today the relay's kind:39002 is the
answer to "who's in this channel?" ([NIP-CL](NIP-CL.md) calls it the
canonical roster). That's fine for deciding who can read and post in the
channel, because the relay enforces that anyway. It's not fine for anything
that grants authority *outside* the relay. If an agent harness answers
whoever is in some channel, then whoever controls the relay decides whom the
agent obeys.

The obvious fix is to have readers rebuild the list themselves from the
signed requests that changed it (kinds 9000 and 9001). That stops working as
soon as more than one key can change the list. Say the owner demotes an
admin at 3pm. The admin can still sign an add dated 2pm, and nothing proves
it was written later, because the author of an event picks its `created_at`.
Every fix for that is worse than the problem: a trusted clock, cascading
removals, or routing every change through one key anyway.

So this NIP routes every change through one key, and makes that key's list
the list. With a single signer there's nobody else whose signature can be
backdated, and the newest list the authority signed is simply the truth.

## Kinds

| Kind | Name | Signer | Purpose |
|------|------|--------|---------|
| `9007` | Create group | creator | Gains a `membership_authority` tag |
| `39000` | Group metadata | relay | Gains `membership_authority` and `community` tags |
| `39002` | Group members | **authority** | The member list, signed by the authority instead of the relay |
| `9000`, `9001`, `9021`, `9022` | Put user, remove user, join, leave | requester | Become requests the relay stores but doesn't apply |
| `9023` | Request decision | authority | Approves or declines a pending request |

`9023` is a placeholder number until this NIP is accepted.

## Naming the authority

A channel gets a membership authority when it's created, and only then. The
kind:9007 carries one tag:

```jsonc
["membership_authority", "<authority pubkey, hex>"]
```

- The value is a 64-character lowercase hex key. A creator who wants to be
  the authority puts its own key there.
- The authority can't change for the life of the channel. Allowing it would
  raise the question of which of the old authority's lists still count, and
  this NIP doesn't try to answer that. To change authorities, create a new
  channel.
- A kind:9002 that carries `membership_authority` MUST be rejected.

The relay repeats the tag on the channel's kind:39000, so a reader can find
out which key to trust:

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

Kind:39000 is still relay-signed, so it's for discovery only. A reader
that grants anything outside the relay has to learn the authority some other
way (see [Readers](#readers)).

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
- `t` (the channel type, first) and `P` (the creator) are two of the
  channel identity tags [NIP-CL](NIP-CL.md) puts on channel-state events,
  with the same values. They keep NIP-CL's discovery filters (such as
  `{"kinds":[39002],"#p":["<me>"],"#t":["group"]}`) working for these
  channels. Label `t` tags are left off, because labels can change without
  the authority, and the relay can't re-sign the authority's list to
  follow them. Find these channels by label through kind:39000.
- `community` is the UUID of the community the channel belongs to, the same
  value [NIP-GG](NIP-GG.md)'s `community` tag carries. It binds the list to
  one community, so it can't be replayed into another one on the same relay
  or a different relay. The relay repeats it on the channel's kind:39000 as
  `["community", "<community UUID>"]`, which is how the authority learns it
  when the channel is created.
- Each `p` tag is one member, and its third element, the role, is
  required: `owner`, `admin`, `member`, `guest` or `bot`. Roles never come
  from channel settings such as `join_role`, so every reader gets the same
  privileges from the same signed bytes. A key appears at most once.
- The list names at least one `owner`. Owners and admins keep their usual
  powers over the channel's settings (kind:9002), and an owner can still
  delete it (kind:9008). Ownership moves only when the authority publishes
  a list that moves it. The usual "only an owner can grant owner" and "last
  owner can't be demoted" rules don't apply, because nobody but the
  authority writes the list. The creator isn't made an owner at creation;
  they're whatever the first list says.
- Every list is the whole list. There are no diffs.

Kind:39002 is addressable, keyed by signer, kind and `d`. So the authority's
list and any list the relay signs live at different addresses and can never
replace each other.

### What the relay does with it

A relay MUST accept a kind:39002 for a channel with a membership authority
only when all of these hold:

1. The event is signed by the channel's `membership_authority`.
2. It's newer than every list the relay has accepted for the channel.
   Newer means a later `created_at`,
   or the same `created_at` and a lower `id` (NIP-01's tie-break). The
   relay keeps that mark for the life of the channel.
3. Its `d`, `t`, `P` and `community` tags match the channel.
4. Every addition and role change passes the checks the relay would apply
   to a kind:9000 from a channel owner adding that person at that role: community membership,
   the roles the channel type allows, a group's people-only rule, and an
   agent's own `channel_add_policy`, with the authority as the one adding
   it. So the authority can't put an agent anywhere its owner hasn't
   allowed. People already on the list at the same role keep their place
   and aren't checked again, so renewing a list or removing someone never
   fails because of an unrelated entry. If any change fails, the relay
   rejects the whole list and changes nothing.
5. Its `created_at` is no more than 10 minutes ahead of the relay's clock,
   so one far-future list can't lock out every list after it.
6. It names at least one `owner`.

It MUST reject every other kind:39002 for the channel, from any signer.

When it accepts one, the relay brings the channel's membership in line with
it, exactly as if it had applied the adds, role changes and removals one at
a time. People the list drops are removed the way kind:9001 removes them, so
their history stays (it still counts for rules like "a private channel that
once had other members can't be made open"). The same notices fire as for
those individual changes (the member-joined and removal system messages and
membership notifications), and none fire when a request is only stored.
Everything that already follows membership keeps working from there: who can
read, who can post, who can change settings, who sees the channel at all. The relay derives the
channel's kind:39001 (admins) from the roles in the list, as it does today.

Until the authority publishes its first list, the channel has no members.
An authority SHOULD publish one right after the channel is created.

The authority doesn't need to be a channel member to do its job. It still
has to be allowed on the relay (NIP-42 authentication and the community's
admission rules apply as usual). Whatever the channel's visibility, it may
publish lists and decisions for the channel and read its pending requests. That's all: it doesn't get to read or post
anything else in the channel unless its own list makes it a member.

### Archive and deletion

- The current list can't be deleted. The relay rejects a kind:5 or kind:9005
  that targets it. The authority changes membership only by publishing a
  newer list.

- While a channel is archived, the relay stores no new requests and
  accepts no decisions, and pending requests stay pending. It still accepts
  a new list that only removes people or keeps them as they are, so the
  authority can always remove someone. A list that adds someone or changes
  a role waits until the channel is unarchived.
- When a channel is deleted, its pending requests go with it, and the relay
  stops serving its list.

Neither of these is something an off-relay reader can verify. To revoke
access for those readers, the authority publishes a list without the people
it's removing, or stops republishing and lets the current list run out (see
[Freshness](#freshness)).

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

When it stores a kind:9000 that names someone without a role, the relay
records the role that person would get (the channel's `join_role` at that
moment), so a later settings change can't change what the request asked
for. Before storing a request, the relay applies the checks it would apply to the
same event in any channel (for example, `admin_adds` still limits who can
send a kind:9000). A request that would fail those checks is rejected as it
is today. A request that passes is stored, and the relay answers `OK` true
with a message that starts with `pending:`. That's not one of NIP-01's
prefixes, so a client MUST read `true` here as "stored", not "applied". A
relay MAY cap how many pending requests one key can have in a channel, and
reject more with `rate-limited:`. It MAY also drop requests that have been
pending longer than it's willing to keep them; a dropped request is simply
gone, neither approved nor declined.

Leaving is a request too. That's deliberate: the list might mirror some
outside source, such as a company directory, and a self-leave the authority
never saw would make the two disagree. The authority decides.

Requests are readable like any other event in the channel: anyone in the
community can read them in an open channel, and only members can read them
in a private one. The requester can always read their own.

A request is settled by the authority's kind:9023 decision, or withdrawn
by the requester with a NIP-09 kind:5. Nobody else can remove a pending
request: the relay refuses a kind:9005 that targets one. A request stays pending until one of
those happens; a client never guesses from timestamps whether a list
"reflects" a request.

The authority can also change the list without any request. A request is a
way to ask, not the only way in.

### Decision

```jsonc
{
  "kind": 9023,
  "pubkey": "<authority pubkey>",
  "content": "<optional reason>",
  "tags": [
    ["h", "<channel id>"],
    ["e", "<request event id>"],
    ["p", "<target pubkey>", "approved"],
    ["p", "<target pubkey>", "declined"],
    ["a", "39002:<authority pubkey>:<channel id>", "<id of the list that applies it>"]
  ]
}
```

- `e` names one pending request.
- There's one `p` for each target of the request, each `approved` or
  `declined`. For a kind:9021 (join) or kind:9022 (leave), the target is
  the request's author. For a kind:9000 or kind:9001, the targets are the
  people it names (a kind:9000 can name up to 100). A decision settles the
  whole request, so it names every target.
- `a` points at the list that carries the approved changes, with that
  list's event id as its third element. It's required when anything is
  approved, and the authority publishes that list before the decision.
  It's omitted when everything is declined.

A relay MUST reject a kind:9023 that isn't signed by the channel's
membership authority, whose `e` doesn't name a pending request in that
channel, or whose `p` tags don't match the request's targets. When anything
is approved, it MUST also reject one whose `a` doesn't name, by event id,
the channel's current list (the newest it has accepted, not an older one),
or whose list doesn't carry every approved change: the
person present at the requested role for an add, present at any role for a
join, and absent for a removal or leave.

The requester and every target can always read a decision that names them,
even after it removes them from a private channel.

## Readers

A reader that needs to know a channel's real membership, especially one that
grants something outside the relay, follows these rules:

1. **Pin the list.** Know the authority's key, the channel id and the
   community from somewhere the relay doesn't control, for example the
   configuration of the thing being protected. Kind:39000 is fine for
   finding a channel, but it's relay-signed, so it can't tell such a reader
   which key to trust.
2. Use the newest kind:39002 at `39002:<authority>:<channel id>` whose
   `community` matches. Ignore every other kind:39002.
3. Remember the newest list it has seen, durably, so a restart doesn't
   forget it, and never go back to an older one. This only protects a
   reader after first contact: a new reader, or one that lost its state, can
   be handed a stale list. Freshness is what covers that case.
4. Check [freshness](#freshness) before granting anything.

A signature proves the authority wrote a list. It doesn't prove the list is
current, and it doesn't change who controls access on the relay itself: the
relay still enforces reading and posting on its own server.

Here's what that buys against a hostile relay:

- It **can't** add anyone, or change a role, because it can't sign as the
  authority.
- It **can't** roll the list back for a reader that follows rule 3.
- It **can** withhold a newer list. Without freshness, that would keep a
  removed member admitted. With it, the reader fails closed once the list
  it has runs out.

### Freshness

A reader that grants something outside the relay needs to know the list it
holds is still current, and a hostile relay can always withhold the newer
one. So a list MAY carry `["valid_until", "<unix seconds>"]`, and the
authority republishes it before then, changed or not. (This isn't NIP-40's
`expiration`, because a relay drops an expired event, and the relay should
keep enforcing this one; see below.)

A reader granting something outside the relay MUST treat a list past its
`valid_until` as granting nothing, and MUST NOT grant anything from a list
with no `valid_until`. How long to set it is the authority's call: it's the longest a
removed member can keep access if the relay hides their removal.

The relay keeps enforcing a list past its `valid_until` until a newer one arrives, so
access on the relay itself doesn't lapse because the authority was briefly
unavailable.

## One signer, on purpose

Only the authority signs member lists. Admins can request changes but they
never sign the list, and that's what keeps backdating off the table. If
several people need to approve changes, the authority should be a service
that acts on their requests, not several people sharing a key.

The cost is that nothing changes until the authority acts, so the authority
has to be around. That's easy for a service and hard for a person who's
offline. It's a big part of why this is opt-in rather than how every channel
works.

## Relation to NIP-CL

NIP-CL says a client relying on channel-state tags MUST check that the
relay's key signed the event. For a channel with a membership authority, the
kind:39002 is the exception: the client checks the authority's signature
instead. A relay-signed membership answer (for example, NIP-CL's compact
membership modes) can still find a channel, but a reader that grants
anything outside the relay uses the pinned, current list from
[Readers](#readers).

## Support

A relay that supports this NIP lists `buzz-membership-authority` in its
NIP-11 `supported_extensions`.

A relay that doesn't support it will most likely ignore the tag and create
an ordinary channel. So the check is the client's job: before creating one,
check NIP-11 for the extension, and after creating it, check that the
returned kind:39000 carries `membership_authority`. If it doesn't, the
channel isn't protected; treat that as a failure.

### Implementation note

Buzz's relay rejects client-submitted 39000–39003 today
(`is_relay_only_kind`), and its group-state reads look rows up by the
relay's key. Implementing this means letting the authority's kind:39002
through for these channels only, and having the reads that use membership
(access checks, discovery, `#p` queries) use the authority's row for them.

## Open questions

- **Large channels.** The whole list lives in one event, and a few thousand
  members makes an event of hundreds of kilobytes. That's fine for the lists
  this is aimed at, and a problem for big channels. They'd need the list
  split across events, or a cap.
- **Changing authorities.** Not allowed here. A new channel works for now,
  but key rotation will eventually want something better.
- **Which channel types.** This is written for any NIP-29 channel. It may
  make sense to start with groups only.

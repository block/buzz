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
| `39000` | Group metadata | relay | Gains a `membership_authority` tag |
| `39002` | Group members | **authority** | The member list, signed by the authority instead of the relay |
| `9000`, `9001`, `9021`, `9022` | Put user, remove user, join, leave | requester | Become requests the relay stores but doesn't apply |
| `9023` | Request rejection | authority | Declines a pending request |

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
    ["membership_authority", "<authority pubkey>"]
    // ...the usual group metadata tags
  ]
}
```

Kind:39000 is still relay-signed, so a reader that needs to be fully
independent of the relay has to learn the expected authority some other way
(see [Readers](#readers)).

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
    ["p", "<member pubkey>", "admin"],
    ["p", "<member pubkey>", "member"],
    ["p", "<member pubkey>"]
  ]
}
```

- `d` is the channel id.
- `t` and `P` are the channel identity tags [NIP-CL](NIP-CL.md) puts on
  every channel-state event, in the same order and with the same values,
  including any label `t` tags. They keep NIP-CL's discovery filters (such as
  `{"kinds":[39002],"#p":["<me>"],"#t":["group"]}`) working for these
  channels.
- Each `p` tag is one member, with an optional role as its third element
  (`owner`, `admin`, `member`, `guest` or `bot`). A member with no role gets
  the channel's `join_role`. A key appears at most once.
- Every list is the whole list. There are no diffs.

Kind:39002 is addressable, keyed by signer, kind and `d`. So the authority's
list and any list the relay signs live at different addresses and can never
replace each other.

### What the relay does with it

A relay MUST accept a kind:39002 for a channel with a membership authority
only when all of these hold:

1. The event is signed by the channel's `membership_authority`.
2. Its `created_at` is later than the list the relay currently holds for the
   channel.
3. Its identity tags match the channel's.

It MUST reject every other kind:39002 for the channel, from any signer.

When it accepts one, the relay replaces the channel's membership with exactly
the members and roles the list names. Everything that already follows
membership keeps working from there: who can read, who can post, who can
change settings, who sees the channel at all. The relay derives the
channel's kind:39001 (admins) from the roles in the list, as it does today.

Until the authority publishes its first list, the channel has no members.
An authority SHOULD publish one right after it creates the channel.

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

Before storing a request, the relay applies the checks it would apply to the
same event in any channel (for example, `admin_adds` still limits who can
send a kind:9000). A request that would fail those checks is rejected as it
is today. A request that passes is stored, and the relay answers `OK` true
with a message that starts with `pending:`.

Leaving is a request too. That's deliberate: the list might mirror some
outside source, such as a company directory, and a self-leave the authority
never saw would make the two disagree. The authority decides.

Requests are readable like any other event in the channel: anyone in the
community can read them in an open channel, and only members can read them
in a private one. The requester can always read their own.

A request is settled in one of three ways:

- **Approved.** The authority publishes a list that reflects it. A client
  shows a request as approved once a list newer than the request reflects
  the change.
- **Rejected.** The authority publishes a kind:9023 (below).
- **Withdrawn.** The requester deletes it with a NIP-09 kind:5.

The authority can also change the list without any request. A request is a
way to ask, not the only way in.

### Rejection

```jsonc
{
  "kind": 9023,
  "pubkey": "<authority pubkey>",
  "content": "<optional reason>",
  "tags": [
    ["h", "<channel id>"],
    ["e", "<request event id>"],
    ["p", "<requester pubkey>"]
  ]
}
```

A relay MUST reject a kind:9023 that isn't signed by the channel's
membership authority, or whose `e` doesn't name a pending request in that
channel.

## Readers

A reader that needs to know a channel's real membership, especially one that
grants something outside the relay, follows these rules:

1. Find the authority. Read it from kind:39000, or better, know it from
   somewhere the relay doesn't control (for example, the identity the reader
   already trusts to own the thing being protected).
2. Use the newest kind:39002 for the channel signed by that authority.
   Ignore every other kind:39002.
3. Remember the newest list it has seen, and never go back to an older one.

Here's what that buys against a hostile relay:

- It **can't** add or remove anyone, because it can't sign as the authority.
- It **can't** roll the list back for a reader that follows rule 3.
- It **can** withhold a newer list, or drop requests. That delays changes.
  It never grants anyone access.

## One signer, on purpose

Only the authority signs member lists. Admins can request changes but they
never sign the list, and that's what keeps backdating off the table. If
several people need to approve changes, the authority should be a service
that acts on their requests, not several people sharing a key.

The cost is that nothing changes until the authority acts, so the authority
has to be around. That's easy for a service and hard for a person who's
offline. It's a big part of why this is opt-in rather than how every channel
works.

## Support

A relay that supports this NIP lists `buzz-membership-authority` in its
NIP-11 `supported_extensions`. A relay that doesn't MUST reject a kind:9007
that carries `membership_authority`, so a channel is never quietly created
without the protection its creator asked for.

## Open questions

- **Large channels.** The whole list lives in one event, and a few thousand
  members makes an event of hundreds of kilobytes. That's fine for the lists
  this is aimed at, and a problem for big channels. They'd need the list
  split across events, or a cap.
- **Changing authorities.** Not allowed here. A new channel works for now,
  but key rotation will eventually want something better.
- **Which channel types.** This is written for any NIP-29 channel. It may
  make sense to start with groups only.

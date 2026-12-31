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
| `9007` | Create group | creator | Gains a `membership_authority` tag |
| `39000` | Group metadata | relay | Gains `membership_authority` and `community` tags |
| `39002` | Group members | **authority** | Signed by the authority instead of the relay. May carry `membership_authority` to [change authorities](#changing-authorities) |
| `9000`, `9001`, `9021`, `9022` | Put user, remove user, join, leave | requester | Stored as requests, not applied |
| `9023` | Request decision | authority | New: approves or declines a pending request |

`9023` is a placeholder number until this NIP is accepted.

## Scope

A membership authority can be named on a stream, forum or group channel.
DMs, solo chats and system channels can't have one. Roles are the six Buzz
already uses: `owner`, `admin`, `member`, `guest`, `bot` and `writer`. The
usual limits by channel type (a group stays people-only) are part of the
contract the authority SHOULD keep (see [What the authority
promises](#what-the-authority-promises)).

## Naming the authority

A channel gets a membership authority when it's created, or later, when an
owner [upgrades](#upgrade) it. At creation, the kind:9007 carries one tag:

```jsonc
["membership_authority", "<authority pubkey, hex>"]
```

- The value is a 64-character lowercase hex key. A creator who wants to be
  the authority puts its own key there.
- Settings never change the authority: a kind:9002 that carries
  `membership_authority` MUST be rejected. The authority changes only
  through a signed list (see [Changing authorities](#changing-authorities)).

The relay repeats the tag on the channel's kind:39000, along with the
community the channel belongs to, in [NIP-GG](NIP-GG.md)'s `community` tag
format. A relay that supports this NIP puts that tag on every channel's
kind:39000, with or without an authority, so an owner can copy it into an
[upgrade](#upgrade) list:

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

Kind:39000 is relay-signed, so it's for discovery only. The same goes for
the kind:9007, which never establishes an authority by itself: a relay can
sign a fake one with a key it controls. A reader that doesn't trust the
relay learns the authority, and the fact that a channel
has one, from somewhere the relay doesn't control (see [Readers](#readers)).
An update to kind:39000 never moves a reader's pin.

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
    ["p", "<member pubkey>", "", "owner"],
    ["p", "<member pubkey>", "", "admin"],
    ["p", "<member pubkey>", "", "member"]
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
  replayed into another community. The authority reads it from the
  channel's kind:39000 after creation, or, if it doesn't trust the relay,
  takes it from its own configuration.
- `valid_until` is how long a reader outside the relay may rely on the list
  (see [Freshness](#freshness)).
- Each `p` tag is one member: `["p", <pubkey>, "", <role>]`. The third
  slot is NIP-01's relay hint and stays empty; the role comes fourth. That's
  the shape Buzz's relay-signed kind:39002 already uses, so a kind:39002
  reads the same whoever signed it. A key appears at most once.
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
ordering), is no more than 10 minutes ahead of its clock, and is no
further behind its clock than it allows for any event. It MUST reject
every other kind:39002 for the channel. An authority signs a list when it
publishes it, so an online authority never meets the second limit.

A list may also hand the channel to another authority, or back to the
relay; see [Changing authorities](#changing-authorities).

When it accepts one, the relay makes the channel's membership exactly the
list, as if it had applied the adds, role changes and removals one at a
time. People the list drops are removed the way kind:9001 removes them, so
their history stays. The same notices fire as for those individual changes,
and none fire when a request is only stored. Everything the relay says
about membership (access checks, the kind:39001 admins it derives, in the
shape it uses today, NIP-CL's `#p` channel lists and compact membership
modes) follows the list.

Nothing else changes membership in these channels. The relay doesn't
auto-join anyone into one (a default channel can't have a membership
authority, and a 9002 that would make one a default is rejected), and
moderation can't remove someone from the channel directly. The
community's bans and admission rules decide who can connect to the relay at
all (the authority's narrow access, below, skips the admission rules but not
a ban), which is a different question from who's in the channel. Someone on the
list whom the community has banned is still on the list; they just can't
connect. A relay MUST refuse any moderation action that would remove a
channel member directly (for example, a kick from report resolution) for
these channels, and MUST NOT turn it into a community ban on its own.
Removing someone from the channel goes through the authority: a community
moderator who wants someone out sends a kind:9001, which the relay stores
as a request like any other (see [Requests](#requests)). A community ban is
its own action, taken by whoever is allowed to ban.

Until the authority publishes its first list, a channel created with one
has no members. The relay adds none from the kind:9007: the creator doesn't
become an owner, and a kind:9007 that carries both `membership_authority`
and initial `p` members MUST be rejected, so nothing is silently dropped or
turned into requests. An upgraded channel starts from the list that
upgraded it.

For a channel created with an authority, until the relay accepts that
authority's first list, the creator may delete the channel with kind:9008.
Nobody is an owner yet, so without this a channel whose authority never
publishes (a mistyped key, or a service that never comes online) could
never be deleted, and a group would keep its name for good. Once the relay
accepts a list, only its owners can delete the channel. An upgraded
channel never needs this: the upgrade list names its owners.

The authority doesn't need to be a channel member, or a member of the
channel's community. It still authenticates with NIP-42. The relay MUST let
the key named in a channel's `membership_authority` publish that channel's
kind:39002 lists and kind:9023 decisions. It MUST also let it read that
channel's pending requests (kinds 9000, 9001, 9021 and 9022), the kind:9023
decisions it signed there, its kind:39000 and its kind:39002 (unless its
own current list names it a `writer`), in open and private channels alike,
whether or not the key is in the community. When the channel's current
authority reads those request kinds in that channel, the relay returns only
pending requests, even if the authority is also a member and including when
it fetches a request by id. Unless the authority wrote it, the relay
doesn't return it a decided request, or a kind 9000, 9001, 9021 or 9022
event applied before an [upgrade](#upgrade). A withdrawn request is
deleted, so nobody gets it. A request already delivered on a live
subscription is not retracted when it is later decided or withdrawn. The
authority needs the kind:39000 for the `t`, `P` and `community` it signs
into a list, and it can read back the list it published. The grant follows
the channel's current authority: a handoff or upgrade moves it to the next
key and ends it for the outgoing one. It covers only that channel and those
kinds. It gives no other community access, and the authority reads more of
the channel only if its own list makes it a member. A community ban wins:
if the community has banned the authority's key, the relay gives it none of
this access. Its list, already published, stays in force, but it can't
publish or read through the relay until it is unbanned.

The authority can't fetch the request behind a decision it already made
unless it wrote that request, so one that needs to know later what a
request asked for keeps its own copy. Before it signs a list that carries
out a request, it SHOULD fetch the request again by id, and drop it if the
relay no longer returns it: the requester may have withdrawn it. A
withdrawal can still arrive after that check. The relay then rejects the
decision but keeps the list, and the authority publishes another list if
the change shouldn't stand.

### Who can read the list

In an open channel, anyone in the community and the channel's authority can
read the list. In a private channel, members, the authority, anyone the
current list names, and anyone the current list removed from the one before
it can read it, except a key that's a `writer` on the current list, or that
the current list removed while it was a `writer`. A `writer` can't read the
channel at all, the list included; it learns its own membership from the
relay's membership notices. A reader outside the relay can get it from
anywhere: the signature is what matters, not where it came from.

In a private channel with an authority, the authority can also read its
kind:39000, even when it isn't a member (see above), because it needs the
channel's `t`, `P` and `community` to sign a list. So can the channel's
creator until the authority's first list, so it can check that the channel
got its authority (see [Support](#support)). The kind:39000 carries the
channel's name and description, but no messages.

### Archive and deletion

- The current list can't be deleted, and neither can a handoff or upgrade
  list the relay still serves. The relay rejects a kind:5 or kind:9005 that
  targets one, so a reader that missed a change can always find it.
- A decided request and its kind:9023 can't be deleted either. The relay
  rejects a kind:5 or kind:9005 that targets one, so the record of who asked
  and what the authority answered stays whole.
- While a channel is archived, the relay stores no new requests and accepts
  no withdrawals. It still accepts the authority's decisions, so the
  authority can approve or decline requests that would otherwise stay
  pending, and any list from the authority, so it can always remove someone,
  or name a new owner who can unarchive the channel.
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

The relay applies the checks it would apply to the same event in any
channel (for example, `admin_adds` still limits who can send a kind:9000),
and rejects a request that fails them. One addition: a community moderator,
meaning a key the relay would let resolve reports in the community, may
send a kind:9001 in these channels even without a role in the channel, so a
moderator acting on a report can ask the authority to remove someone. The
relay skips the role checks for a moderator's kind:9001, even when the
moderator also has a role in the channel, since the authority decides
anyway, so it can name an owner or admin too. It's stored and decided like
any other kind:9001, and the moderator can read its own request and the
decision even in a private channel it can't otherwise read. Unlike other
channels, a kind:9000 or kind:9001 that names several people is rejected
whole if the checks refuse any one of them. Each person is checked against
the current list; earlier people in the same request don't count as added.
So a stored request's targets are exactly the people it names: every `p` in
a kind:9000 or kind:9001 is a target, including a kind:9001, which
elsewhere acts only on its first `p`. A request that would change nothing
gets the same `OK` it gets in any channel and isn't stored: a kind:9021
from someone already on the list at any role (a `writer` too, as
elsewhere), a kind:9000 whose targets are all already listed at the role it
asks for, or a kind:9001 or kind:9022 whose targets are all already off it.
In particular, a private channel still takes no kind:9021, so the way into
a private authority channel is a kind:9000 from a member, or the authority
adding someone on its own. A request that passes is stored, and the relay
answers `OK` true with a message that starts with `pending:`. A client MUST
read that as "stored", not "applied". Only the requester can withdraw a
pending request and only the authority can settle one, so a relay SHOULD
cap pending requests both per key in a channel and per channel, counting
every request kind together, and reject more with `rate-limited:`. A
request identical to one the same key already has pending (same kind, same
targets and, for a kind:9000, same roles) isn't stored again; it gets the
same `pending:` answer.

A role in a kind:9000 is what the requester asked for. The role the person
gets is whatever the authority's list says. So approving a kind:9000 that
asks to change someone's role says only that they're still on the list; it
says nothing about the role.

Leaving is a request too. The list might mirror an outside source, such as
a company directory, and a self-leave the authority never saw would make
the two disagree.

Requests are readable like any other event in the channel, except by the
channel's authority, which gets only the pending ones and its own (see
[What the relay does with it](#what-the-relay-does-with-it)). The requester
can always read their own.

A request stays pending until the authority decides it (kind:9023) or the
requester withdraws it with a NIP-09 kind:5, even after they've been
removed from the channel. Nobody else can remove one: the relay refuses a
kind:9005 that targets a pending request. The relay keeps a request, and
its decision, for as long as it keeps the channel, except as below.
Deleting an account doesn't edit the list either: the deleted key stays on
it until the authority publishes one without it, and it can't connect in
the meantime. Deleting an account does remove that key's requests, pending
or decided, along with its other events. So does the relay operator's
content moderation, which happens outside the protocol and isn't a
kind:9005: an operator can take down a request, pending or decided, as it
can any stored event. A pending request taken down this way is gone
without a decision. A decision whose request went either way stays,
unless it's taken down itself: its `p` tags still say who was approved or
declined, and a reader treats its `request` as deleted. An operator can
also take down a kind:9023 or a served list, since it can always withhold
events; a reader that relies on one gets it from somewhere else or treats
it as missing. Taking down a list doesn't change membership on the relay:
the channel keeps the membership that list applied, and the next list
still has to be newer than the one taken down.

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
    ["p", "<target pubkey>", "", "approved"],
    ["p", "<target pubkey>", "", "declined"]
  ]
}
```

- The `request` `e` names one pending request.
- There's one `p` for each target, with an empty relay hint and then
  `approved` or `declined`. For a kind:9021 or kind:9022 the target is the
  request's author. For a kind:9000 or kind:9001, the targets are the
  people it names. A decision settles the whole request.
- The `list` `e` names the list that carries the approved changes. It's
  required when anything is approved, and MUST be omitted when everything
  is declined.
- The reason is allowed in a group too. A group otherwise takes no event
  with content, but a decision is the authority's answer, not a post.

A relay MUST reject a kind:9023 that isn't signed by the channel's
authority, whose `request` doesn't name a pending request in the channel,
or whose `p` tags don't match the request's targets exactly: one `p` per
target, each `approved` or `declined`, with no missing, repeated or extra
targets. It MUST reject one that carries more than one `request` or `list`
`e`, or a `list` when everything is declined. When anything is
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

## Changing authorities

A channel's authority changes only through a signed kind:39002 carrying one
more tag:

```jsonc
["membership_authority", "<next authority pubkey, hex, or none>"]
```

From that list on, the named key signs the channel's lists. `none` hands
the channel back to the relay. The relay can't do either on its own: an
upgrade needs an owner's signature, and a handoff needs the outgoing
authority's. In both, the switch and the first signed list are the same
event, so there's never a moment when the channel has an authority but no
signed list.

When the authority is the channel's creator, every list it signs MUST
carry `membership_authority` naming its own key, except a handoff, whose
tag names the next key or `none` (example 26; example 18 is the general
case of a handoff to `none`). A reader pinned to the creator counts only
the creator's lists that name a key (step 0), so an untagged list would
strand a new reader.

### Upgrade

An owner of a channel without an authority can give it one. The owner
signs a full, [well-formed](#reader-algorithm) list for the channel whose
`membership_authority` names the new authority. That can be the owner's own
key or any other key, such as a service's, which doesn't have to be a
member first.

A relay MUST accept the list as an upgrade when its signer holds the
`owner` role on the channel's current membership, the channel has no
authority, isn't a default channel and isn't archived, the list names a
key (not `none`), matches the channel's `d`, `t`, `P` and `community`, is
newer than every list the relay has accepted or signed for the channel
(including its own lists and handoff lists from before the channel went
back to the relay), is no more than 10 minutes ahead of the relay's
clock, and is no further behind it than the relay allows for any event.
It MUST reject an
upgrade list that fails any of these. When it accepts one, as one atomic
step, the relay:

- makes the channel's membership exactly the list, as for any accepted list;
- records the named key as the channel's authority, and re-signs kind:39000
  with `membership_authority`;
- stops serving its own kind:39002 for the channel.

From then on the channel works like one created with that authority. Its
first list from the authority has to be newer than the upgrade list. If the
owner named another key, the owner's later lists are rejected like anyone
else's, and the relay keeps serving the upgrade list, as it does a handoff
list, until it accepts a newer list from the owner that replaces it. A
reader pinned to the creator finds the authority only through that list
(step 0 of the [reader algorithm](#reader-algorithm)), and the list stays
readable under the rule in [Who can read the list](#who-can-read-the-list),
with the upgrade list in place of the current list.

As with any authority's list, the relay doesn't enforce the channel's
role limits on an upgrade list (a group's people-only rule, for example);
the signer is trusted to keep them, as in [What the authority
promises](#what-the-authority-promises).

Upgrading changes what people see. Joining an open channel becomes a
request, and `join_role` stops applying, because roles come only from the
list. The kind:9000, 9001, 9021 and 9022 events the relay applied before
the upgrade stay in the channel as they were. They aren't requests, and
the relay refuses a decision that names one. As a best effort, a client
treats as pending only a request newer than the most recent upgrade list
that no decision names; the authority sees the relay's pending set
directly.

The upgrade is signed by an owner the relay vouches for. A reader outside
the relay can check that signature, but it can't check that the signer was
an owner, except when the signer is the channel's creator (see
[Security considerations](#security-considerations)).

### Handoff

The authority can hand the channel to another key, or back to the relay, by
publishing a list whose `membership_authority` names the next key, or
`none`. It's accepted under the usual rules for the authority's lists, and
it replaces the authority's earlier lists, so a reader pinned to the
outgoing authority finds it where it already looks. A tag naming the
current authority changes nothing.

When it accepts a handoff, as one atomic step, the relay applies the list,
records the next authority (or none) and re-signs kind:39000 (on a handoff
to `none` it also signs its own kind:39002, as below), and from then on
rejects every list from the outgoing key while it isn't the authority.
It keeps serving the handoff list for as long as it keeps the channel,
even after the next authority publishes, unless the outgoing key becomes
the authority again and replaces it. That way a reader that missed a
handoff can still catch up: it asks for the kind:39002 its `A` signed,
finds the handoff, follows the key it names, and repeats until it reaches
the current authority. A handoff list stays readable under the rule in
[Who can read the list](#who-can-read-the-list), with the handoff list in
place of the current list.

- **To another key:** the handoff list stays the membership until the new
  authority publishes a newer list. Pending requests stay pending, for the
  new authority to decide.
- **To `none`:** the channel becomes an ordinary channel, starting from the
  handoff list. The relay signs its kind:39002 again, each one newer than
  the handoff list, and applies requests as it does elsewhere. Its first
  one, with the handoff list's members and roles, is signed in the same
  step as the handoff, so a client never has to treat the handoff list as
  the membership. It's dated `max(now, handoff created_at + 1)`, so it can
  be just past a handoff dated at the 10-minute limit, and clients accept
  it. It carries no `membership_authority` and no `valid_until`. Pending
  requests are dropped as if withdrawn: the relay deletes them in the same
  step. Decided requests and their decisions stay, readable as before. An
  owner can upgrade the channel again later. A reader pinned to the creator
  follows a later upgrade the creator signs; any other reader that followed
  the channel to `none` needs a fresh pin.

No owner or admin takes part in a handoff, and none can block or force one.

## When changes take effect

- **On the relay:** when it accepts the list. A kick or approved leave
  takes effect then, not when the request was sent.
- **Off the relay:** when the reader sees the newer list, or when the old
  list's `valid_until` passes, whichever comes first.

## Readers

A reader that grants something outside the relay follows these rules:

1. **Pin the list.** Know the channel id, the community, and either the
   authority's key or the channel creator's key, from somewhere the relay
   doesn't control, such as the configuration of the thing being protected.
   A creator pin lets the reader follow the upgrades the creator signs,
   including one after the channel went back to the relay. For a channel
   created with an authority, pin the authority.
2. Follow the [reader algorithm](#reader-algorithm).
3. Remember the newest valid list it has seen, durably, and never go back
   to an older one. This only protects a reader after first contact.
   Freshness covers the rest.

The relay serves one current list per channel. Any query for a channel's
kind:39002 that has no `authors` filter, `#p` queries included, returns
only the current list: the current authority's newest, the relay's own
while the channel has no authority, or the handoff or upgrade list until
the new authority publishes. A `#p` query returns it only if it names a key
in the `#p` filter. If an operator took the current list down (see
[Requests](#requests)), such a query returns nothing until a newer list
exists; it never falls back to an older one. An empty answer doesn't by
itself mean the channel has no members: a client that can still read the
channel, asks for its list by `#d` without `#p`, and gets none treats the
membership as unknown and keeps the last list it had. A removal notice, a
deleted channel or lost access still ends its use of that list. A query
that names `authors` returns those signers' lists, so a pinned reader can
still follow upgrades and handoffs. A client that trusts the relay, and so
doesn't check lists against a pin, takes that one list as the channel's
membership and ignores `valid_until`. A live subscription or a cache can
hold lists from several signers for one channel, because kind:39002 is
replaceable per signer. Of those, the newest by NIP-01's ordering is the
current one, whoever signed it. Such a client gets none of the protections
below: it's exactly as good as the relay.

A relay that notifies people about a membership change (kind:44100 when
someone is added or their role changes, kind:44101 when someone is removed)
sends the notification only after it serves the kind:39002 that reflects
the change. A client treats the notification as a hint to read the list
again, not as a promise of what it will get: a deleted channel has no list,
and a read can still return the one from before the change. A `writer`
can't read the list, so it has only the notification.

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

Given the pinned key `A`, channel `C`, community `G` (and, if it
knows them, the channel type and creator, which `t` and `P` must then
equal), and the
newest valid list it remembers (`H`, if any), a reader handles each
kind:39002 it sees like this:

0. **A creator pin finds the authority through the creator's upgrades.**
   This step applies only while a reader pinned to the creator `X` has no
   `H`, or its `H` names `none`. Then it looks for `X`'s upgrades: lists
   signed by `X` whose `membership_authority` names a key. It takes the
   newest one that's newer than `H` and checks it as below; once that list
   becomes `H`, `A` is the key it names. In this state, a list from `X`
   with no `membership_authority`, or one naming `none`, grants nothing and
   doesn't count toward `H`. Once an authority is found, steps 1–4 handle
   every list, including the authority's own handoffs, even when the
   authority is `X` itself. An upgrade from `X` seen while a live
   authority other than `X` holds the channel is set aside and checked
   again once that chain ends at `none`.
1. **Malformed lists are ignored.** A list is malformed unless it's signed
   by `A`, has exactly one `d` equal to `C`, one `community` equal to `G`,
   exactly one `t` whose value is `stream`, `forum` or `group`, exactly one
   `P` holding a 64-character lowercase hex key, at most one `valid_until`
   holding a decimal integer (digits only, no sign or leading zeros, at
   most 2^63−1), and `p` tags each with exactly four elements (a
   64-character lowercase hex key, an empty relay hint, and one of the six
   roles), no key twice, and at least one `owner`. `d`, `community`, `t`,
   `P` and `valid_until` each have exactly two elements, the name and the
   value. `community` is a lowercase, hyphenated UUID and must equal `G`
   exactly. At most one `membership_authority`, with exactly two elements,
   whose value is a 64-character lowercase hex key or `none`. Tags this NIP
   doesn't name, such as `alt`, are ignored. A malformed list doesn't count
   toward `H`.
2. **Lists from the future wait.** A list more than 10 minutes ahead of the
   reader's clock is set aside and checked again later.
3. **Older lists are ignored.** A list that isn't newer than `H` by NIP-01's
   ordering (later `created_at`, or the same `created_at` and a lower `id`)
   changes nothing.
4. Otherwise the list becomes `H`. If it carries `membership_authority`
   naming a key other than `A`, that key becomes `A`: lists from the
   outgoing key stop counting, unless a later handoff names it again. If it
   names `none`, the
   chain ends: the list still grants until its `valid_until`, and the reader
   accepts no list for `C` after it, except a newer upgrade from the creator
   when it's pinned to the creator (step 0).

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
| 9c | nothing | list from `A` with a `p` tag `["p", <key>, "member"]` (no relay hint) | ignored (malformed) |
| 9d | nothing | list from `A` with `["d", C, "extra"]` | ignored (malformed) |
| 10 | nothing | list from `A` at T+3600 | set aside until within 10 minutes |
| 11 | nothing | list from `A`, no `valid_until` | becomes `H`, grants nothing |
| 12 | `H` with `valid_until` T−1 | nothing newer | grants nothing |
| 13 | `H` with `valid_until` T−1 | older list with `valid_until` T+3600 | ignored, still grants nothing |
| 14 | `H` granting key `K` | newer list from `A` without `K` | becomes `H`, `K` no longer a member |
| 15 | `H` from `A` | newer list from `A` naming `B` as authority | becomes `H`, grants; pin moves to `B` |
| 16 | pin moved from `A` to `B` | newer list from `A` | ignored (malformed: not signed by `B`) |
| 17 | pin moved from `A` to `B` | list from `B` older than the handoff | ignored (older) |
| 18 | `H` from `A` | newer list from `A` naming `none` | becomes `H`, grants until its `valid_until`; no later list counts |
| 19 | creator pin `X`, nothing | list from `X` naming `K` as authority | becomes `H`, grants; pin moves to `K` |
| 20 | creator pin `X`, nothing | list from `X` with no `membership_authority` | grants nothing (a relay-era list, not a managed one) |
| 21 | creator pin `X`, nothing | upgrade list signed by another owner `O` | ignored (malformed: not signed by `X`) |
| 22 | creator pin `X`, `H` from `K1` naming `none` | newer list from `X` naming `K2` | becomes `H`, grants; pin moves to `K2` |
| 23 | creator pin `X`, `H` from a live `K1` | newer list from `X` naming `K2` | set aside until `K1`'s chain ends; forever if `K1` never hands off |
| 24 | creator pin `X`, nothing | two lists from `X`, seen together, naming `K1` and, newer, `K2` | the newer becomes `H`; pin moves to `K2`. Seen one at a time: `K1` first, example 23 applies; `K2` first, `K1` is older and ignored. Readers split only if `X` broke the MUST NOT: had `K1` handed off to `none`, a reader that fetches that list ends on `K2` (example 22) |
| 25 | creator pin `X`, `H` is `X`'s upgrade naming `X` | newer list from `X` naming `X` | becomes `H`, grants (`X` is the authority) |
| 26 | creator pin `X`, `H` from `X` as authority | newer list from `X` naming `K2` | becomes `H`, grants; pin moves to `K2` (a handoff) |
| 27 | `A` = `K1`, `H` from `K1`; missed `K1`'s handoff to `K2`, `K2` has since published | asks for `K1`'s list, gets the handoff naming `K2`, then `K2`'s newer list | handoff becomes `H` and `A` = `K2` (step 4), then `K2`'s list becomes `H`, grants |

## Agent harnesses

A harness that decides whom an agent answers from the relay's ordinary
channel membership gives whoever runs the relay full control of that agent:
the relay can add anyone to the channel. A harness that needs control the
relay can't grant uses a membership authority and follows
[Readers](#readers).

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
signature instead. A client that trusts the relay may skip that check and
take the one current list the relay serves, as [Readers](#readers)
allows. A relay-signed membership answer (such as NIP-CL's compact
membership modes) can still find a channel, but a reader that grants
anything outside the relay uses the list from [Readers](#readers).

NIP-CL's and Buzz's NOSTR.md channel-type rules, such as a group having
no agents, are rules the relay enforces when it decides membership. In a
channel with a membership authority the relay applies the authority's list
as published (see [What the authority promises](#what-the-authority-promises)),
so those rules bind the authority only as a SHOULD. Likewise, NOSTR.md's
rule that a group's creator becomes its owner doesn't apply: a channel
created with an authority, group or not, has no owner until the
authority's first list names one.

## Security considerations

Changing authorities leaves gaps that a reader outside the relay can't
close. These are known and accepted.

- **Upgrades by an owner who isn't the creator rest on the relay.** Owner
  roles granted after creation come only from relay-signed lists. A reader
  can check an upgrade list's signature, but not that its signer was an
  owner, so a hostile relay could accept an upgrade from any key and present
  the result as genuine. A reader pinned to the creator ignores such an
  upgrade (example 21). To follow it, the reader has to be given the new
  authority's key out of band, or accept the relay's word for that one step.
- **Only the relay knows whether the creator is still an owner.** A creator
  demoted after creation can still sign an upgrade. The relay rejects it,
  but a reader pinned to the creator can't tell and would follow it. A
  creator pin trusts the creator for as long as the channel has no
  authority.
- **Upgrades only while there's no authority.** The creator MUST NOT sign an
  upgrade while the channel has an authority. The relay rejects one, but a
  reader pinned to the creator that hasn't seen the live authority's lists
  can't tell, and follows it (as in example 24, when `K1` is in fact still
  live), parting ways with the relay. Each time the channel has no
  authority, another owner SHOULD sign at most one upgrade, and an authority
  SHOULD sign at most one handoff: the relay accepts only the first, readers
  outside it can't see which, and a key that signs two splits the readers
  that follow it.
- **A lost key can't hand off.** A channel whose authority's key is gone
  stays with that key; to move on, create a new channel. A stolen key can
  hand the channel to the thief, which is no worse than before, since a
  stolen key can already sign any list.
- **A handoff to the wrong key strands the channel.** A handoff needs
  nothing from the next key, and the outgoing key is cut off at once, so
  handing to a mistyped or unreachable key leaves the channel with an
  authority nobody holds, and no owner can recover it. An authority SHOULD
  confirm it can reach the next key before handing off. At creation the
  same mistake is recoverable: until the relay accepts the authority's
  first list, the creator can delete the channel (see
  [What the relay does with it](#what-the-relay-does-with-it)).
- **Kind:39000 is discovery only,** before and after any change. An update
  to it never moves a reader's pin.

## Support

A relay that supports this NIP lists `buzz-membership-authority` in its
NIP-11 `supported_extensions`.

A relay that doesn't will most likely ignore the tag and create an ordinary
channel. Before creating one, a client checks NIP-11 for the extension.
After creating it, it checks that the returned kind:39000 carries
`membership_authority`. If it doesn't, the channel isn't protected, and the
client treats that as a failure.

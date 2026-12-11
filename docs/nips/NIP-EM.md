NIP-EM
======

Everyone Mentions
-----------------

`draft` `optional`

**Depends on**: NIP-01 (basic event format), NIP-29 (relay-based groups), NIP-CL (channel types and membership notices)

## Abstract

This NIP defines one tag by which a chat message addresses every person in its
channel at once, written as `@everyone` in the message body:

```json
["mention-all", "people"]
```

The tag is a single channel-wide marker. It does not list recipients. Each
reader decides from the tag, its own membership and its own mute settings
whether the message addresses it.

This NIP defines the marker and how clients read and write it. Relay delivery
of marked events through push (NIP-PL) and live mention subscriptions (NIP-LM)
is deferred to a later extension (see [Relay behavior](#relay-behavior)).

## Motivation

A Buzz mention is a `p` tag per addressed pubkey. Addressing a whole channel
that way has three problems:

- **Size.** Clients cap addressed recipients per message (the Buzz desktop
  client allows 32), and large channels exceed any reasonable cap.
- **Phone alerts.** A NIP-PL subscription MAY carry `suppress.p_tags_max`, which
  drops a wake for an event with more `p` tags than the threshold. A message
  that `p`-tags a whole channel is exactly what that gate drops, so the people
  it was meant for get no phone alert.
- **Mute.** Readers treat a `p` tag for themselves as a direct mention, which
  commonly bypasses channel mute. A channel-wide ping is not personal and should
  respect mute.

A single marker avoids all three. Its cost is that a reader without this NIP
gets no mention alert from the marker: it sees the text `@everyone` and treats
the message as it treats any other channel message. That fails quietly, never
loudly.

## Non-Goals

- **Agents.** The `people` value addresses people only. Addressing every agent
  in a channel is a separate question (agent roster size, and whether agents
  should answer a group ping at all) and is left to a later value.
- **Permissions.** This NIP defines no sender restriction. Communities MAY add
  one later; a relay that enforces one rejects the event at write time.
- **Relay delivery.** Push, live mention subscriptions and relay-computed
  activity for marked events are left to a later extension.

## Terminology

The key words MUST, MUST NOT, SHOULD, SHOULD NOT and MAY are as defined in
RFC 2119.

- **marker**: a tag of exactly two elements, `mention-all` and a value defined
  here.
- **channel**: the NIP-29 group named by the event's `h` tag.
- **eligible channel**: a channel whose NIP-CL channel type is `stream` or
  `forum`. Every other type, including `dm`, `group`, `workflow`, `system` and
  types added later, is not eligible.
- **accept time**: when the relay accepted the event.
- **person**: a channel member that is not an agent. Each reader decides this
  for itself: an agent runtime knows it is an agent, and a person's client knows
  it is not. This NIP adds no new classification. Clients that count or list the
  people a marker addresses (for example to show a sender how many people it
  will alert) use their existing agent classification, and different clients
  MAY count differently; the count is informational and never changes who is
  addressed.

## The tag

```json
["mention-all", "<value>"]
```

| Value    | Addresses |
|----------|-----------|
| `people` | every person who was a member of the channel at accept time, except the author |

Rules:

1. The marker is valid only on a `kind:9` event with exactly one `h` tag whose
   value is a nonempty channel id, in an eligible channel. Readers MUST ignore
   it on any other kind, including `kind:40003` edits, and in any channel that
   is not eligible.
2. A reader MUST ignore a `mention-all` tag with an unknown value, so later
   values can be added without old readers mis-alerting.
3. A reader MUST ignore a `mention-all` tag that does not have exactly two
   elements. `["mention-all", "people", "extra"]` is ignored.
4. Duplicate markers with the same value mean the same as one.
5. Only the tag addresses. A body that contains `@everyone` without the tag
   is plain text and MUST NOT alert. A tag without visible text still
   addresses; clients SHOULD write both.
6. A message MAY carry the marker and ordinary `p` tags. A reader that is
   both `p`-tagged and addressed by the marker treats the message as one direct
   mention, never two alerts. `p` tags keep their existing meaning, including
   for agents.
7. A writer MUST NOT expand the marker into a `p` tag per channel member, in
   the same event or another one. That would reintroduce the size, phone-alert
   and mute problems above.

## Reading

### Who is addressed

A reader is addressed by a `["mention-all", "people"]` marker when all of these
hold:

- the event and channel meet rule 1;
- the reader is a person, not an agent;
- the reader is not the event's author;
- the reader was a member of the channel at accept time.

In a channel whose only person is the author, for example a personal chat with
agents, the marker addresses nobody.

Membership is fixed at accept time. A person who joins later is not addressed;
a person who leaves later does not undo an alert they already got. Evidence a
reader MAY use:

- **Live events.** For an event newly accepted by the relay and delivered on
  a live subscription while the reader is a member, the reader MAY treat its
  current membership as membership at accept time. Events a subscription
  returns as its initial or reconnect replay are history, not live events.
- **History.** For any other event, including one read during catch-up, a
  reader MUST NOT alert. It MAY count the event as a channel-wide mention (for
  example in unread counts) only when it has authoritative evidence tying its
  membership to this event's acceptance, such as a relay-derived recipient
  record (see [Relay behavior](#relay-behavior)). Comparing the `created_at` of
  membership notices with the event's is not such evidence: `created_at` is
  signed by the author and need not match accept time, and NIP-CL notices are
  hints. Without authoritative evidence, the reader treats the event as an
  ordinary channel message.

Until a reader knows the channel's type, it MUST treat the channel as not
eligible. A live event that arrives before the type is known is therefore not
alerted; once the type is known, the reader MAY re-evaluate it under the
history rule above. This is deliberately conservative: it can miss an alert,
but never alerts in a channel that is not eligible.

### What an addressed reader does

A client:

- SHOULD alert as a channel-wide mention, a category distinct from direct
  mentions, so people can turn it off separately;
- MUST respect channel mute for the marker: in a channel the reader has muted,
  the marker does not alert, does not raise the channel's mention count and
  does not surface the message as a mention in activity views. If the reader is
  also `p`-tagged, the `p` tag keeps its existing behavior;
- MAY keep any rule it already applies to which authors can alert it. For
  example, a client that does not alert for messages written by other people's
  agents MAY keep doing so for this marker.

The `people` marker never addresses an agent. Agent runtimes MUST NOT treat it
as a request to them. Other mechanisms still apply as they would to any channel
message: an explicit `p` tag still addresses an agent, and a watch that matches
the event still observes it.

### Copies and edits

The marker addresses only the event that carries it.

- A forward, quote or copy of a marked message is a new event. It carries the
  marker only if its own author chose to address the channel, in its own words.
  A client MUST NOT copy the marker from the original when forwarding or
  quoting.
- A thread reply that carries the marker addresses the whole channel, like a
  top-level message. A copy of that reply posted to the channel is a new event
  and does not inherit the marker.
- An edit (`kind:40003`) neither adds nor repeats an alert, whatever its body
  says. Removing `@everyone` from the visible text in an edit does not undo the
  original alert.

## Writing

A client that writes the marker:

- MUST only write it on events that meet rule 1;
- SHOULD only offer it in eligible channels with at least one other person, and
  MAY also withhold it from channels it presents as personal chats;
- SHOULD show the sender, before they send, how many people the message will
  alert.

## Relay behavior

A relay needs no change to support this NIP. It stores and serves a marked
event as it does any `kind:9` event. Readers that see the event live can alert
on it themselves.

The marker does not change the meaning of any existing query or subscription.
In particular, a `#p` filter matches only `p` tags: a relay MUST NOT return an
event for a `#p` filter, including a NIP-LM live mention subscription, merely
because it carries the marker. A NIP-PL lease likewise matches marked
events only through its existing selectors, and `suppress.p_tags_max` counts
only `p` tags.

A relay MAY keep a derived record of who a marked event addressed (for example
for activity history), computed from membership at accept time. That record is
not part of the event.

Push delivery, live mention delivery and relay activity for marked events,
including how a client discovers support, selects only channel-wide mentions,
recovers after reconnect and mutes them per channel, are left to a later
extension. That extension MUST keep the accept-time membership rule above,
and MUST define when a reader may alert for an event it fetches after a push
wake, since the history rule above otherwise forbids that alert.

## Compatibility

- **Readers without this NIP** see `@everyone` as text. They give no mention
  alert from the marker, though they may still alert as they do for any channel
  message.
- **Agent runtimes** need no change: the marker does not address them, and they
  keep waking on `p` tags.
- **Later values** (for example one that also addresses agents) MUST be safe
  for readers that ignore them, per rule 2.

## Example

```json
{
  "kind": 9,
  "content": "@everyone the cohort lab starts in ten minutes",
  "tags": [
    ["h", "<channel id>"],
    ["mention-all", "people"]
  ]
}
```

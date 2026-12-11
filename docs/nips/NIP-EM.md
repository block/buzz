NIP-EM
======

Everyone Mentions
-----------------

`draft` `optional`

**Depends on**: NIP-01 (basic event format), NIP-29 (relay-based groups), NIP-PL (push leases), NIP-LM (live mention subscriptions)

## Abstract

This NIP defines one tag by which a chat message addresses every person in its
channel at once, written as `@everyone` in the message body:

```json
["mention-all", "people"]
```

The tag is a single channel-wide marker. It does not list recipients. Each
reader decides from the tag, its own membership and its own mute settings
whether the message alerts it.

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
sees only the text `@everyone` and gets no alert. That fails quietly, never
loudly.

## Non-Goals

- **Agents.** The `people` value addresses people only. Addressing every agent
  in a channel is a separate question (agent roster size, and whether agents
  should answer a group ping at all) and is left to a later value.
- **Permissions.** This NIP defines no sender restriction. Communities MAY add
  one later; a relay that enforces one rejects the event at write time.
- **Recipient lists.** No pubkey list is computed or stored, by the client or
  the relay.

## Terminology

The key words MUST, MUST NOT, SHOULD, SHOULD NOT and MAY are as defined in
RFC 2119.

- **marker**: a `mention-all` tag whose second element is a value defined here.
- **channel**: the NIP-29 group named by the event's `h` tag.
- **person**: a channel member that is not an agent. A pubkey is an agent when
  the reader's existing agent classification says so (for example a `bot` role
  in the channel, or an agent profile with NIP-OA owner attestation). This NIP
  adds no new classification.

## The tag

```json
["mention-all", "<value>"]
```

| Value    | Addresses                         |
|----------|-----------------------------------|
| `people` | every person who is a channel member when the reader evaluates the event |

Rules:

1. The marker is valid only on `kind:9` channel messages that carry an `h`
   tag. Readers MUST ignore it on any other kind, including `kind:40003` edits.
2. A reader MUST ignore a `mention-all` tag with an unknown value, so later
   values can be added without old readers mis-alerting.
3. Duplicate markers with the same value mean the same as one.
4. Only the tag addresses. A body that contains `@everyone` without the tag
   is plain text and MUST NOT alert. A tag without visible text still
   addresses; clients SHOULD write both.
5. A sender SHOULD NOT add the marker to direct-message or one-person
   channels, and readers MAY ignore it there.
6. A message MAY carry the marker and ordinary `p` tags. A reader that is
   both `p`-tagged and addressed by the marker treats the message as one direct
   mention, never two alerts.

## Reading

When a reader receives a `kind:9` event with a `["mention-all", "people"]`
marker, it is addressed when all of these hold:

- the reader is a person, not an agent;
- the reader is a member of the channel;
- the reader is not the event's author.

A client SHOULD then:

- **alert** as a channel-wide mention, a category distinct from direct
  mentions, so people can turn it off separately;
- **respect channel mute**: a muted channel does not alert, does not raise its
  unread mention count and does not surface the message as a mention in
  activity views, unless the reader is also `p`-tagged;
- keep any rule it already applies to who can alert it. For example, a
  client that does not alert for messages written by other people's agents MAY
  keep doing so for this marker.

Agents and agent runtimes MUST NOT treat the `people` marker as addressing
them. It never wakes an agent.

### Copies and edits

The marker addresses only the event that carries it.

- A forward, quote or copy of a marked message is a new event. It carries the
  marker only if its own author chose to address the channel, in its own words.
  A client MUST NOT copy the marker from the original when forwarding or
  quoting.
- An edit (`kind:40003`) neither adds nor repeats an alert, whatever its body
  says. Removing `@everyone` from the visible text in an edit does not undo the
  original alert.

## Writing

A client that writes the marker:

- SHOULD only offer it in channels with more than one person;
- SHOULD show the sender, before they send, how many people the message will
  alert;
- MUST NOT also add a `p` tag per channel member to reach old readers. That
  would reintroduce the size, phone-alert and mute problems above.

## Relay behavior

A relay MAY ignore the marker and store the event as it stores any `kind:9`
event. Readers still work: desktop clients that see the event live can alert
on it themselves.

A relay that serves activity history or push MAY treat the marker as an
addressed delivery to every person in the channel, at the time it stores the
event. If it does:

- **Push (NIP-PL).** The marker does not count toward `suppress.p_tags_max`,
  since the event carries no `p` tags for it. A relay SHOULD offer the
  channel-wide mention as its own subscription class so clients can mute it
  per channel.
- **Mentions (NIP-LM).** A relay MAY return marked events to a live mention
  subscription for a member's pubkey. It MUST advertise that in its NIP-11
  `live_mentions` object before clients rely on it. A client MUST NOT assume a
  relay matches the marker against `#p` filters.
- **Membership** is evaluated when the event is stored. A person who joins
  later is not retroactively addressed.

## Compatibility

- **Readers without this NIP** see `@everyone` as text and do not alert.
- **Agent runtimes** need no change: they wake only on `p` tags.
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

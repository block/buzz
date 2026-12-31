NIP-VC
======

Message View Context
--------------------

`draft` `optional` `client`

A client may attach a snapshot of the conversation being viewed to a
`kind:9` question in a private chat with the sender's own agents. This lets an
agent resolve phrases such as "this channel" without confusing the viewed
conversation with the question's delivery channel.

## Tags

```json
[
  ["h", "<question-delivery-channel-id>"],
  ["buzz:view", "channel", "<viewed-channel-id>"],
  ["buzz:view", "thread", "<thread-channel-id>", "<thread-root-event-id>"]
]
```

There is at most one tag of each subtype. The `channel` tag has exactly three
elements; the optional `thread` tag has exactly four. A thread may belong to
a different channel. Channel IDs are nonempty strings of at most 256 Unicode
code points without control characters. Thread roots are 64 lowercase hex
characters. Unknown or malformed subtypes and duplicate subtypes MUST NOT be
used to resolve a reference. The community is the community carrying the
event; these tags never refer across communities.

The writer captures the visible view when the sender submits the question,
before asynchronous preparation, and retains those exact tags through queued
delivery and retries. Hidden retained tabs do not count. A later message may
carry a new snapshot. Tags contain identifiers only, not a copy of the viewed
conversation or its title. Clients MUST omit the snapshot from shared chats.

## Interpretation and authority

View context is optional, sender-supplied evidence. It does not change the
message's audience, thread, notifications, or reply destination. The `h` and
ordinary thread tags retain those meanings. It grants no read/write authority,
does not add members, and is not a request to publish in the viewed source.
Agents read referenced content using their own ordinary permissions.

Agents may consult the snapshot for view-relative questions. Explicit targets
and established conversational references take precedence. An unrelated
question does not become a question about the snapshot. If the referent is
ambiguous, absent or inaccessible, agents should clarify or explain that
limitation rather than assume the delivery channel was intended.

## Compatibility

No new kind, relay processing or storage migration is required. Relays store
and deliver these tags as ordinary signed message metadata. Older clients
ignore them and render the unchanged message content. Harnesses can expose
the tags in the message's ordinary event record; they are never instructions
or higher-trust routing context. Consumers that do not understand this
extension retain their existing behavior.

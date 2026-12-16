# NIP-TT: Thread Titles

> Buzz draft. This is not an upstream standardized NIP.

NIP-TT lets the author of a channel message say that the message is only the
title of its thread: the content is in the replies. A client can then show the
message as one compact line in the channel timeline, not as a full message.

## Tag

A thread title is a regular kind `9` channel message with exactly one
`thread-title` tag, with exactly two elements:

```json
["thread-title", "1"]
```

For example, with placeholder IDs:

```json
{
  "id": "<NIP-01 event ID>",
  "pubkey": "<author hex pubkey>",
  "created_at": 0,
  "kind": 9,
  "tags": [
    ["h", "<channel ID>"],
    ["thread-title", "1"]
  ],
  "content": "Release checklist",
  "sig": "<NIP-01 signature>"
}
```

The claim holds only when all of these are true:

- the event is kind `9`;
- it is top level: it has no NIP-10 `e` tag with the `reply` marker, so it
  starts a thread rather than replying in one;
- it has exactly one `thread-title` tag, and that tag is `["thread-title", "1"]`.

Any other value, a tag with extra elements, or a repeated tag claims nothing,
and the message shows as an ordinary message. The tag is part of the signed
event, so only the author can make the claim.

## Claims in edits

The author can also make or withdraw the claim later, in a kind `40003` edit
of the message. This lets the author turn a message whose thread became the
real conversation into a title after the fact, and undo that.

An edit carries a decision when it has exactly one `thread-title` tag with
exactly two elements:

- `["thread-title", "1"]` makes the claim;
- `["thread-title", "0"]` withdraws it.

For example, with placeholder IDs:

```json
{
  "kind": 40003,
  "pubkey": "<the original message's pubkey>",
  "tags": [
    ["h", "<channel ID>"],
    ["e", "<original message ID>"],
    ["thread-title", "1"]
  ],
  "content": "<the message's current content, unchanged>"
}
```

The claim's state is the decision of the newest edit that carries one, signed
by the same key that signed the original message. Without such an edit, the
original's own tag decides, as above. The original must be a top-level kind
`9` message for an edit to claim.

- An edit without a `thread-title` tag, such as an ordinary text correction
  from a client that does not know this tag, carries no decision and leaves
  the claim as it was. Withdrawing therefore needs the explicit `"0"` value;
  leaving the tag out is not enough.
- An edit with any other value, extra elements or a repeated tag carries no
  decision.
- An edit signed by any other key never carries a decision, even where it may
  replace the content, as an agent owner's edit of the agent's message can.
- Edits are ordered as for content: newest `created_at` first, then by ID.

An edit that makes or withdraws a claim should copy the content and keep the
attachments, custom emoji and other display tags as they are, so readers that
ignore the tag see the message unchanged. Content with leading or trailing
whitespace is copied trimmed, as every edit's content is. A client should
write the edit only once it holds the message's newest edit, read from the
relay rather than assumed from a possibly stale view, with a `created_at`
after that edit's. When that newest edit is signed by another key, such as an
agent owner's, the client should not write a decision: copying the signer's
own body would replace the other edit. Readers do not mark an edit as an edit
when it is a well-formed decision by the original's signer that changes
nothing else the message shows; an edit that trimmed the content does change
it.

## Presentation

Buzz shows a thread title as one line: the author, a thread mark, the title
text (with an attachment mark when the message carries files) and the time.
Opening the line opens the thread, where the message renders in its normal
thread form with its attachments (an `audience: agents` root still expands on
click, like other agents-only messages). The line keeps the message's
reactions, Reply and message actions, and any accessories that describe work
the message started.

When the message has visible text, the title text is that body with Markdown
flattened and spoilers hidden, the same way notifications show it. When a
message carries attachments and leaves no visible text, Buzz instead supplies a
plain title from a single attachment's display name or a generated label (voice
note, kind, or count) rather than running inline renderers on it.

A claim on the original message describes the content the author sent. Buzz
shows the full message instead of the line when:

- the claim comes from the original, and the current content, after an edit,
  holds more than one line;
- the message would show as an empty title (no visible text and no
  attachments);
- a message renderer handles the message;
- the message has an `audience` tag of `details`, so its brief stays.

A title with an `audience` tag of `agents` shows as the same line and stays
quiet: it doesn't fold into a run of agent activity, and like other
agents-only messages it never counts as unread or notifies.

A claim made in an edit covers the content the author keeps, however many
lines it has: the title is the whole content flattened onto one line and cut
off where the line ends. Buzz derives it from the content rather than from a
title the edit supplies, so the line can only show words the message itself
holds. Opening the thread shows the message in its normal thread form with its
attachments.

## Compatibility

Clients that do not know the tag ignore it and show an ordinary message, which
reads the same. Authors should therefore keep a thread title's content short
and readable on its own.

Clients that do not know claims in edits keep showing the message in full, or
keep following only the original's tag. Older clients that do not show
attachment-bearing messages as thread titles keep showing them in full while
preserving their attachments. An ordinary edit from such a client leaves an
edit's claim in place, since it carries no decision.

A client may offer a viewer preference to fold consecutive title lines into
gutter marks, with the title rows available in an inline tray. This changes
only their presentation; the messages and their threads keep their meaning.

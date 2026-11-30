# Narrated message actions

Typing `/me passes out` sends a normal chat message whose signed content is
exactly `/me passes out`. Supporting clients display a compact action row with
the sender's avatar and an italicized sentence, such as *Alex passes out*.
The sender's name comes from the event author's identity in the current
community, never from a name embedded in the message.

## Recognition

Only the exact lowercase prefix `/me ` at the start of a message, followed by a
non-whitespace body, is an action. Trim surrounding whitespace from the displayed
action body without changing the saved content. `/me`, `/me   `, `/meeting`,
`/ME waves`, a quoted command, a code block, and `\/me waves` remain ordinary
messages. Actions may span multiple lines.

This is a presentation convention for existing messages, not a new event type.
Keep the existing message kind, channel and thread tags, mentions, attachments,
and delivery flow. There is deliberately no new kind: older clients retain a
readable `/me …` fallback, and search, unread counts, notifications, moderation,
edits, deletion, reactions, and replies retain normal message behavior.

## Presentation

Actions are authored messages, visually distinct from both speech bubbles and
relay-generated system notices. Show the author's avatar and name on every
action, including consecutive actions, the viewer's own messages, and DMs.
Use a small avatar and normal-size italic action text with readable contrast;
put clock time above the narration. Align the small avatar's leading edge with
ordinary message avatars and center it vertically on the narration's first line.
Keep the text to its right, with wrapped lines, reactions, and reply controls
aligned under the narration. Keep edit
markers available. Profile labels render literally.
Consecutive actions within the same minute share one visible timestamp, while
each action retains its own avatar, name, and accessible time.
Keep links, mentions, emoji, and attachments usable inside the action body.

Do not group an action with neighboring speech bubbles. Keep the usual message
menu, reply, reaction, copy, edit, and delete affordances. Editing into or out of
the `/me ` prefix changes presentation based on the latest effective content;
the edit composer and copied message retain the original authored prefix.

This does not change presence or profile status. It records something someone
narrated at a particular moment in a conversation.

## Integration decision

This is a proposed cross-client presentation contract. Compatibility with
existing events does not by itself establish that the feature belongs in core.
Resolve the packaging through UX contribution review before release.

The desktop/web project prefers plugins. Its current `registerMessage` contract
replaces the message body, while the host owns the avatar, byline, grouping,
selection, and message controls. A body plugin can offer italic narration in the
ordinary row today. The full presentation above also changes those host-owned
parts. A plugin can own a whole conversation page, but would then take on that
page's conversation experience. It must not reach into host DOM or override
private host CSS to simulate a row extension.

| Approach | Tradeoff to review |
| --- | --- |
| Existing body plugin | Small, optional experiment with ordinary host avatar and byline placement; does not implement the full proposed row. |
| Plugin plus a generic host presentation extension | Can retain host-owned identity, selection, and controls while making interpretation optional; needs an agreed extension contract and fallback on hosts that lack it. |
| Built-in client presentation | Consistent behavior without plugin installation, but changes default conversation UI and historical presentation for everyone who upgrades. Requires a product decision. |

The Flutter client currently has no equivalent conversation plugin runtime.
That difference calls for an explicit mobile rollout decision; it does not
justify bypassing the desktop project's plugin policy. None of these approaches
requires a relay change for the prefix convention described here.

## Compatibility and migration

The proposed convention is deliberately read-time and reversible. It requires
no relay upgrade, database migration, event rewrite, cache reset, or backfill.
Never change a stored event's content, tags, ID, or signature to format an action.
The trimmed body is a display value only; editing and message-copy controls use
the authored content, including `/me `.

| Situation | Result under this convention |
| --- | --- |
| Supporting writer, older reader | The existing message kind contains literal `/me waves`; readers that already support that kind can display it as ordinary text. |
| Older writer, supporting reader | A literal `/me waves` is displayed as narration, even without an action-specific tag. |
| Upgrade with existing history or cached messages | Historical messages beginning with `/me ` also become narration. Their signed bytes stay unchanged. |
| Downgrade or remove the presentation | The same events return to literal `/me …` messages. No reverse migration is required. |
| Edit from an older or newer client | Latest authorized effective content determines presentation. Adding the prefix creates narration; removing it restores speech. Event identity, thread targets, and original send time stay the same. |
| Offline draft, pending send, or retry | Preserve the original text and existing delivery record. Formatting must not sign, republish, or create a second event. Existing delivery guarantees and limitations still apply. |
| Search, notification, CLI, or export without narration support | Ordinary message content remains available, including the prefix. These surfaces do not automatically gain narrated formatting. |

The historical interpretation is a product choice, not a data migration. It also
means the reader cannot distinguish an intentional action from someone who
previously typed the same text literally. Code, quoted commands, and escaped
commands remain ordinary text under the recognition rules above. If preserving
all historical presentation is required, this convention must change before
release; a signed opt-in marker would need a separate send/edit contract and
mixed-version tests. Do not use a client-specific cutoff date.

Roll out readers independently; senders require no capability negotiation.
The compatibility claim is limited to clients that already understand the
underlying message and edit kinds, not every historical Buzz release. Before
shipping, exercise an older supported client with a newly authored action and
an edit in each direction, alongside the current clients. Signing/folding tests
cover ordinary Nostr decoding and historical edit behavior; they do not replace
running an older client.

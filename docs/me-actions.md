# Narrated message actions

`/me passes out` authors an ordinary kind:9 message with readable content
`Alex passes out` and exactly one signed `["treatment", "action"]` tag.
The relay, database, search, unread counts, moderation and notifications keep
handling ordinary messages. No new kind, capability negotiation, migration,
backfill, cache reset or event rewrite is required.

## Authoring and reading

Only a newly composed, leading lowercase `/me ` followed by non-whitespace
text expands. `/me`, `/meeting`, `/ME waves`, code, quoted commands and escaped
commands remain literal. Preserve explicit mentions, reference-only mentions,
attachments, chips and reply targets; never resolve delivery recipients from
the inserted author's name. Capture the display name at send time, flatten its
newlines and escape Markdown punctuation so it reads literally.

The tag is an advisory presentation hint, never identity or authorization.
Supporting readers require one exact two-field tag with value `action`.
Missing, duplicate, malformed and unknown treatments display ordinary text.
**Never recognize actions by parsing received text**, including historical
`/me` messages. Never remove a name from the authored body or prepend a current
profile name. A rename does not rewrite authored prose. Someone can write
another person's name in prose just as in any ordinary message: the avatar,
profile control, signed author and all permissions still identify the signer.
Keep verified agent ownership and execution metadata available.

Text edits retain the original event's treatment. An old editor may omit it;
readers still use the original tag. An edit's tag cannot turn an ordinary
message into an action or remove narration. The edit UI edits the complete
fallback sentence. Deletion, reactions and replies use the original message
ID as usual. A sent-to-channel copy carries the original treatment. A forward
is a quotation with its normal attribution, not a newly authored action.

## Presentation and packaging

Use a small avatar flush with ordinary avatars, with time above. Italic text
sits to its right and centers its first line on the avatar; wrapped text,
reactions and reply controls align under the narration. Every action keeps an
avatar, including the viewer's messages. Consecutive actions in the same minute
share one visible timestamp and retain individually accessible times. Keep
normal profile, copy, reply, reaction, edit and delete controls, links, emoji,
mentions and attachments. This records narration, not presence or profile status.

Desktop/web supplies generic synchronous slash-command expansion and an optional
compact presentation for message renderer contributions. An unbundled example
plugin implements `/me` and matches the action treatment; it is not enabled by
default. Plugin removal or failure restores ordinary readable messages and the
host's author byline. The host retains delivery, identity and controls.
The native mobile prototype implements the same wire contract directly because
it has no conversation plugin runtime. Default mobile rollout remains a product
review decision; it does not require a plugin runtime or a relay feature.

## Compatibility and persistence

| Path | Result |
| --- | --- |
| New writer → old reader or plugin disabled | Readable “Alex passes out”; unfamiliar tag ignored. |
| Old writer → new reader | Ordinary text, including literal `/me waves`. |
| Cached history after upgrade | Existing signed events are unchanged; untagged messages keep their appearance. |
| Text edit from either client version | New reader keeps original treatment; old reader displays the complete edited body. |
| Rename or different profile label | Authored name remains unchanged; profile controls resolve the real author. |
| Unknown or malformed treatment | Ordinary message; no effect on routing, permissions or delivery. |
| Rollback or uninstall | Ordinary fallback text; no reverse migration. |
| Unsigned draft restored on an older client | Draft text remains usable. A draft not yet expanded may send as literal `/me …`. |
| Signed offline send or retry | Preserve the exact signed event, tag, ID and signature. Do not expand again or create a second event. |
| Desktop saved follow-up opened on an old build | Additive optional treatment field; existing natural body and other fields remain readable. An old writer may omit formatting when it publishes. |
| Held desktop send | Gate receives expanded text and treatment together; `conversation.publish` preserves both. |
| Search, notification, export, CLI | Complete ordinary body; no action decoder needed. |

No persistent store version changes. Desktop's queued payload adds only an
optional string field; an older reader may ignore it without losing text,
recipients or attachments. New clients must accept older payloads without that
field. Signed outbox records already retain arbitrary tags. Mobile retains its
existing draft, queue and signed-event journal formats; retries publish the
journaled signature, even if the display name changes while offline.

Before release, verify Stable → Beta and Beta → Stable using the supported
Stable release, including ordinary writes, saved follow-ups, restart and
signed outbox retries. Signed-event tests, deterministic queue tests and local
sample previews supplement that check; they do not establish that a released
older app was run. Record the actual versions and evidence in the PR.

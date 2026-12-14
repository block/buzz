# Latest public post

`POST /channels/latest-public-post` takes `{"channel":"<channel UUID>"}`,
optionally with `"include_content":true`, with a payload-bound NIP-98
signature and the relay's usual community admission. It reads one exact
channel in the community resolved from the request host.

The writer database selects the post and checks that the channel is a listed
open stream or forum in the same statement. Channel membership never expands
this lookup. Private, unlisted, deleted and unknown channels return HTTP 404.
A successful response includes `version: 1`, `community_id`, `channel_id`
and the authenticated `reader` pubkey in lowercase hex. Its `post` is
`{"id":"<event ID>","created_at":<Unix seconds>}` or `null` when the
channel contains no eligible posts. Forum comments are excluded. Stream
messages and diffs are eligible. Ties use ascending event ID.

Only a request with `"include_content":true` gets the post's text, as
`post.content`: the text of its latest live edit, or its own text when it has
none, read in the same statement. `created_at` stays the post's own time. A
request without it never receives the text, so a client that asked its owner
to share only the reference gets only that. `content` is author-written text,
so clients treat it as untrusted data. Relays without text support reject the
unknown field with HTTP 400, so a client that needs the text fails closed
rather than receiving a reference alone.

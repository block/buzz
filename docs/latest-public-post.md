# Latest public post reference

`POST /channels/latest-public-post` takes `{"channel":"<channel UUID>"}`
with a payload-bound NIP-98 signature and the relay's usual community
admission. It reads one exact channel in the community resolved from the
request host.

The writer database selects the post and checks that the channel is a listed
open stream or forum in the same statement. Channel membership never expands
this lookup. Private, unlisted, deleted and unknown channels return HTTP 404.
A successful response includes `version: 1`, `community_id`, `channel_id`
and the authenticated `reader` pubkey in lowercase hex. Its `post` is
`{"id":"<event ID>","created_at":<Unix seconds>}` or `null` when the
channel contains no eligible posts. Forum comments are excluded. Stream
messages and diffs are eligible. Ties use ascending event ID.

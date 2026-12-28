NIP-B7-labels
=============

Blossom Upload Usage
--------------------

`draft` `optional`

This NIP lets a client say how an image it uploads to a [Blossom][] server will be displayed, so the server can prepare the rendition that will be fetched first. It adds one optional `usage` tag to the `kind:24242` authorization event ([BUD-11][]) that uploads already carry, whether to `/upload` ([BUD-02][]) or `/media` ([BUD-05][]). [NIP-B7][] covers how Nostr clients use Blossom.

Buzz defines the tag for its own relay first. Neither the tag nor its values are specific to Buzz, so it can be proposed upstream, as a BUD or an addition to NIP-B7, without changes.

## Tag

An upload's authorization event (signing fields omitted):

```jsonc
{
  "kind": 24242,
  "content": "Upload emoji",
  "created_at": 1708771927,
  "tags": [
    ["t", "upload"],
    ["x", "<sha256 of the blob>"],
    ["expiration", "1708772227"],
    ["usage", "emoji"]
  ]
}
```

| Value | The image is displayed as |
|---|---|
| `emoji` | a custom emoji, drawn inline with text |
| `attachment` | an image attached to a message, shown in a timeline and opened full size |
| `avatar` | a profile picture or icon |

## Clients

- A client MAY add one `usage` tag to an authorization event whose `t` tag is `upload` or `media`, and MUST NOT add more than one.
- A client SHOULD omit the tag when no value fits.
- The tag describes every blob the event authorizes. A client uploading blobs with different usages signs an event for each.
- The tag is a hint. It never changes the blob's hash or URL, so clients publish and fetch the blob as they would without it.

## Servers

- A server treats a missing, repeated or unknown `usage` tag as no hint. It MUST NOT reject an upload because of the tag, so clients can send new values to older servers.
- A server MAY use the hint to choose which renditions to prepare, and when. Every URL a server offers for a blob MUST work whatever the hint said, so a wrong or missing hint costs time, never a missing image.
- The hint MUST NOT change who may upload or read the blob.

## Rationale

The hint is a tag in the authorization event, not a request header:

- The authorization event already belongs to the upload protocol, and it is signed with the upload it describes.
- Servers that implement this NIP accept the tag with any value, so clients can add values without breaking them. [BUD-11][] doesn't say how other servers treat a tag it doesn't define, so this NIP can't promise they ignore it.
- A browser sends a new request header only after a CORS preflight allows it, and every proxy between client and server would have to forward it. The `Authorization` header already reaches the server.

[NIP-96][] uploads carried a similar hint, the `media_type` form field (`avatar` or `banner`). Blossom uploads have no form fields, so the hint moves into the authorization event.

It is one `usage` tag rather than [NIP-32][] `L` and `l` labels. NIP-32 labels describe events for other readers, under a namespace that tells them apart. This hint has one reader, the server receiving the upload, and the event carrying it is never published.

A client that signs authorization events through a generic Blossom library needs a way to add the tag.

## Buzz

[docs/media-handling.md](../media-handling.md#upload-usage) describes what the Buzz relay does with each value.

[Blossom]: https://github.com/hzrd149/blossom
[BUD-02]: https://github.com/hzrd149/blossom/blob/master/buds/02.md
[BUD-05]: https://github.com/hzrd149/blossom/blob/master/buds/05.md
[BUD-11]: https://github.com/hzrd149/blossom/blob/master/buds/11.md
[NIP-B7]: https://github.com/nostr-protocol/nips/blob/master/B7.md
[NIP-32]: https://github.com/nostr-protocol/nips/blob/master/32.md
[NIP-96]: https://github.com/nostr-protocol/nips/blob/master/96.md

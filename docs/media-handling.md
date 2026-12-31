# Media handling

How the relay stores and serves uploaded images, and which file a client
should load for each use. Relay and client changes to media follow these
rules.

## Intent

- **People upload what they have.** Nobody should need to resize a photo or
  an emoji before sharing it. The relay makes the smaller copies.
- **Clients load what they draw.** Fetching and decoding a 5 MB photo to fill
  a 360 px tile wastes network, memory and battery, and slows scrolling. A
  client asks for the variant that fits its drawn size and fetches the
  original only for zoom or download. A viewer may preload the selected
  photo's original for zoom while respecting the user's data-saving
  preferences.
- **The variant name says how an image is used.** Small, frequently drawn
  copies (thumbnails, emoji, timeline images) are worth keeping on disk for
  a long time. Large copies are opened on demand and can be evicted soon
  after. Clients base cache decisions on the variant they asked for, not on
  file sizes.
- **The relay protects clients.** Caps on decoding exist so that one huge
  upload can't push a large file to everyone who sees it. An animation too
  large to resize as an emoji becomes a still frame, not the original.
- **Degrade, don't break.** A variant URL answers with the variant or a
  404, never a larger file. Clients fall back to the original on 404, which
  also covers relays that predate a variant.

## Upload limits

| Check | Limit | Setting |
|---|---|---|
| Image size | 50 MB | `BUZZ_MAX_IMAGE_BYTES` |
| GIF size | 10 MB | `BUZZ_MAX_GIF_BYTES` |
| Video size | 500 MB | `BUZZ_MAX_VIDEO_BYTES` |
| Video length | 30 minutes | `BUZZ_MAX_VIDEO_DURATION_SECS` |
| Audio (MP4) size and length | as video | as video |
| Other files | 100 MB | `BUZZ_MAX_FILE_BYTES` |
| Image pixels | 25 MP (a GIF's canvas) | fixed |

The pixel limit is read from the image header before anything is decoded.
Animated WebP and PNG count as images, not GIFs. Nothing limits the frame
count at upload. The emoji variant caps decoding instead (below).

## Audio

The relay accepts audio as an MP4 with one AAC track and no video. It goes
through the same validator as video: moov before mdat, no metadata boxes
that could carry location, at most one audio track, and the video duration
limit. It is stored as `audio/mp4` at `/media/<sha256>.m4a`, with its
duration in the descriptor, and served inline with byte ranges like video.

Other audio (MP3, WAV, FLAC, Ogg, raw AAC) is still rejected: the relay has
no sanitizer for those containers. Clients convert them to AAC in MP4 before
upload. Clients for older relays, which reject audio-only MP4, add a blank
video track and upload `video/mp4` instead.

## Variants

Every image upload can be read at `/media/<sha256>` plus one of these
suffixes:

| Variant | Suffix | Long edge | Animation | Built | Use |
|---|---|---|---|---|---|
| Thumbnail | `.thumb.webp` (`.thumb.jpg` for older clients) | 320 | always a still | at upload | avatars, composer previews, blurhash |
| Emoji | `.emoji.webp` | 128 | kept | at upload for emoji, else on first request | custom emoji |
| Medium | `.medium.webp` | 1280 | original served | at upload for still attachments, else on first request | timeline images, mobile |
| Large | `.large.webp` | 2560 | original served | on first request | gallery on high-density screens |
| Original | `.<ext>` | as uploaded | as uploaded | — | zoom, download |

An upload builds the thumbnails before it responds. Right after, from the
same decode, it builds the variant its [usage](#upload-usage) reads, holding
the upload's lease until that variant is stored, so deleting the uploader's
media waits for it. Every other variant is built on first request.

Each relay process builds at most two variants at a time, counting the ones
uploads start, and one build per variant: a request for a variant being built
waits up to 5 seconds for it. A build runs to the end even if the request that
started it goes away. If a build ends without a result, such as an upload's
that failed or one whose storage read or write failed, a waiting request
builds the variant itself; if the original can't make the variant, it gets
404. An upload that finds both slots busy leaves its variant to the first
request. A request that finds both slots busy gets:

- **Thumbnails:** 404, as before variants. Shipped clients then try
  `.thumb.jpg`, and show initials if that fails too.
- **Other variants:** 503 with `Retry-After`. Falling back would fetch the
  large file the variant exists to avoid.

Before storing an upload or building a variant, the relay asks storage whether
the object is already there. Storage reads retry only transient failures
(timeouts, rate limiting, server errors), so a missing object answers at once
and a new upload or first variant read doesn't wait on a retry. Writes and
deletes aren't retried.

Private-media read checks gate a read only in `enforce` mode. In `shadow`
mode the relay serves the read at once and runs the check in the background;
reads beyond a per-process cap are not checked. See
[operator-private-media.md](operator-private-media.md).

Two metrics show what clients read and what building costs (uploads are
counted [by usage](#upload-usage)):

- `buzz_media_reads_total` counts every authenticated GET and HEAD of a
  media path once its response status is known, including each range
  request, by `variant` (`original`, `thumb_webp`, `thumb_jpg`, `emoji`,
  `medium`, `large`) and `outcome`:
  - `stored`: served from storage.
  - `built`: built for this request, or by a build it waited for.
  - `original`: a variant path served the original, which fits the variant
    or is an animation it keeps whole.
  - `busy`: every build slot was taken.
  - `missing`: 404, including a read the access gate refuses.
  - `error`: any other failure, such as an unsatisfiable range or a failed
    storage fetch.
- `buzz_media_build_seconds` times each successful build, by `build`:
  - `upload`: everything after the original is stored, from its one decode
    until its last output is stored: the thumbnails, and the variant its
    usage reads. Receiving and validating the body is left out.
  - `thumb`, `emoji`, `medium`, `large`: a build on request, from taking a
    slot (fetching the original, decoding, resizing, encoding) until the
    variant is stored. A `thumb` build stores both thumbnail formats.

  Waiting for a slot is not a build; a request turned away counts as `busy`.

### Rules for every variant

- **Never upscale.** When the original fits within a variant's long edge, the
  variant URL serves the original's bytes and content type, and no copy is
  stored. Thumbnails are the exception: they are re-encoded at the
  original's size, because older clients expect a still WebP or JPEG there.
- **Never a larger file.** When a variant can't be built (the original fails
  to decode, predates today's limits, or the write fails), its URL returns
  404, not the original. A client that asked for a 320 px avatar must not
  receive a 20 MB photo.
- **Upright.** Variants apply the original's EXIF orientation.
- **Same access as the original.** Private-media checks, deletion with the
  original, and the pixel limit apply to every variant.
- **Animated sources keep their original at medium and large.** Resizing
  long animations costs seconds of CPU and hundreds of MB per file, and the
  result is still several MB. Video is the better format for large
  animations. Every GIF counts as animated, a WebP does when its header
  says so, and a PNG does when an `acTL` chunk comes before its image data
  (APNG).

### Emoji variant

Emoji are drawn at 56 px or smaller, so a 128 px file covers a 2× screen.
In order:

1. **128 px or smaller:** serve the original. Nothing is decoded.
2. **More than 500 frames, or more than 200 million pixels across all
   frames** (width × height × frames): serve a 128 px still of the first
   frame. Both counts run while decoding, so an oversized file stops early.
   Serving the original here would push a large file to every client that
   draws the emoji.
3. **Otherwise:** resize every frame to 128 and encode an animated WebP that
   keeps each frame's duration and the loop count. GIF frames of 10 ms or
   less play at 100 ms, as browsers play them.

The pixel cap bounds decoding at about 1.5 s per emoji. The frame cap bounds
encoding near 1 s (about 2 ms a frame at 128 px) and the frames held in
memory at 32 MB; a 2 MB GIF of small frames can hold 12,000 of them. File
size is not a useful cap: a 334 KB GIF can decode to 200 million pixels.

## Blossom authorization

Uploads, GET and HEAD use the request’s effective [NIP-FI](nips/NIP-FI.md)
mode. Virtual evidence requires strict proofs even in Off or Shadow. A
matching server cannot override a mismatched `x` hash on a read. Off requests
without virtual evidence retain permissive verification.

## Upload usage

An upload may say how its image will be displayed with one `usage` tag in its
kind 24242 Blossom auth event: `emoji`, `attachment` or `avatar`
([NIP-B7-labels](nips/NIP-B7-labels.md)). A missing, repeated or unknown tag
counts as no hint. Every image upload stores its thumbnails; the hint picks
the variant also built right after the upload responds:

| `usage` | Also built at upload |
|---|---|
| `emoji` | emoji |
| `attachment` | medium |
| `avatar` | nothing: avatars draw the thumbnail |
| no hint | nothing |

Nothing is built when the original already serves as the variant: when it
fits within the variant's edge, or for an animated attachment, whose medium is
its original. Only clients that send the hint read medium, so an upload without
one builds nothing ahead of a request. Every variant URL works for every
upload, so a wrong or missing hint costs one build on request, never a
missing image. `buzz_media_upload_usage_total` counts accepted image uploads
by `usage`: one of the values, `none` without a tag, or `unknown` for any
other tag.

## Loading media in clients

- **Publish the original URL.** Events keep `{sha256}.{ext}`, and clients
  derive variant URLs only when loading. The relay recognises media in
  events by the original and thumbnail URLs, not other variants.
- **Use the smallest variant that covers the drawn size** × the device pixel
  ratio. Where the browser picks, list medium and large in `srcset` with
  their widths. Use emoji for custom emoji and the thumbnail for avatars.
- **Read the content type, not the URL.** A variant URL can return the
  original's bytes, for example a GIF from `.emoji.webp`.
- **Avoid downloading the same image twice.** Medium and large can already be
  the original ([rules for every variant](#rules-for-every-variant)). When a
  client can tell that the copy it has, or is still downloading, is the
  original or has as many pixels, it should reuse that copy instead of loading
  the original or a larger variant. How it tells is up to the client: the
  bytes may match the hash in the URL, or the image may not be the size a
  resized variant would be. This is best effort; when unsure, load the file
  the view needs. The sender's `imeta` is only a hint: it may save a download,
  but never justify loading the original where a variant would do.
- **Fall back to the original** when a variant returns 404. Relays without
  variants still serve the thumbnail and the original. For emoji, a client
  may show a placeholder instead.
- **Retry on 503** after `Retry-After`. It means the variant is being built;
  falling back would fetch the large file the variant exists to avoid.
- **Load only relay URLs as variants.** Images hosted elsewhere load as
  given.
- **Cache by variant.** Thumbnail, emoji and medium are read often and
  belong in a long-lived cache. Large and the original are opened on demand
  and belong in a short-lived one.

## Why these sizes

| Use | Drawn at (layout px) | On a 2× screen |
|---|---|---|
| Emoji | 12–56 | 24–112 |
| Avatars | 16–96 | 32–192 |
| Timeline image, largest layout | 512×448 | 1024×896 |
| Phone, full width | 390–430 | 1170–1290 (3×) |
| Gallery, fitted | about 1000–1136 wide | about 2000–2270 |

- **128** covers the largest emoji.
- **1280** covers every timeline layout on every screen, and phones.
- **2560** covers the fitted gallery on 2× screens with headroom.
- **Zooming past fit and downloads** need the original.

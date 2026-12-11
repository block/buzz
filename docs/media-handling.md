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
  original only when someone zooms or downloads.
- **The variant name says how an image is used.** Small, frequently drawn
  copies (thumbnails, emoji, timeline images) are worth keeping on disk for
  a long time. Large copies are opened on demand and can be evicted soon
  after. Clients base cache decisions on the variant they asked for, not on
  file sizes.
- **The relay protects clients.** Caps on decoding exist so that one huge
  upload can't push a large file to everyone who sees it. An animation too
  large to resize as an emoji becomes a still frame, not the original.
- **Degrade, don't break.** Every variant URL answers for every image.
  Clients still work against relays that predate a variant by falling back
  to the original.

## Upload limits

| Check | Limit | Setting |
|---|---|---|
| Image size | 50 MB | `BUZZ_MAX_IMAGE_BYTES` |
| GIF size | 10 MB | `BUZZ_MAX_GIF_BYTES` |
| Video size | 500 MB | `BUZZ_MAX_VIDEO_BYTES` |
| Video length | 30 minutes | `BUZZ_MAX_VIDEO_DURATION_SECS` |
| Other files | 100 MB | `BUZZ_MAX_FILE_BYTES` |
| Image pixels | 25 MP (a GIF's canvas) | fixed |

The pixel limit is read from the image header before anything is decoded.
Animated WebP and PNG count as images, not GIFs. Nothing limits the frame
count at upload. The emoji variant caps decoding instead (below).

## Variants

Every image upload can be read at `/media/<sha256>` plus one of these
suffixes:

| Variant | Suffix | Long edge | Animation | Built | Use |
|---|---|---|---|---|---|
| Thumbnail | `.thumb.webp` (`.thumb.jpg` for older clients) | 320 | always a still | at upload | avatars, composer previews, blurhash |
| Emoji | `.emoji.webp` | 128 | kept | on first request | custom emoji |
| Medium | `.medium.webp` | 1280 | original served | at upload | timeline images, mobile |
| Large | `.large.webp` | 2560 | original served | at upload | gallery on high-density screens |
| Original | `.<ext>` | as uploaded | as uploaded | — | zoom, download |

Images uploaded before a variant existed get it on first request. At most two
are built at a time. A request that finds both slots busy gets 503 with
`Retry-After`, not the original, so that overload never sends large files to
clients.

### Rules for every variant

- **Never upscale.** When the original fits within a variant's long edge, the
  variant URL serves the original's bytes and content type, and no copy is
  stored. Thumbnails are the exception: they are re-encoded at the
  original's size, because older clients expect a still WebP or JPEG there.
- **A variant of an image never returns 404.** Only a missing original, a
  file that isn't an image, or a reader without access does. When a variant
  can't be built (the original fails to decode, or predates today's limits),
  the URL serves the original.
- **Upright.** Variants apply the original's EXIF orientation.
- **Same access as the original.** Private-media checks, deletion with the
  original, and the pixel limit apply to every variant.
- **Animated sources keep their original at medium and large.** Resizing
  long animations costs seconds of CPU and hundreds of MB per file, and the
  result is still several MB. Video is the better format for large
  animations. Every GIF counts as animated, and a WebP does when its header
  says so. APNG is treated as a still.

### Emoji variant

Emoji are drawn at 56 px or smaller, so a 128 px file covers a 2× screen.
The relay can't tell an emoji upload from a GIF attachment, so this variant
is built only when someone requests it. In order:

1. **128 px or smaller:** serve the original. Nothing is decoded.
2. **More than 200 million pixels across all frames** (width × height ×
   frames): serve a 128 px still of the first frame. The count runs while
   decoding, so an oversized file stops early. Serving the original here
   would push a large file to every client that draws the emoji.
3. **Otherwise:** resize every frame to 128 and encode an animated WebP that
   keeps each frame's duration and the loop count. GIF frames of 10 ms or
   less play at 100 ms, as browsers play them.

The decode cap bounds CPU at about 1.5 s per emoji. File size is not a
useful cap: a 334 KB GIF can decode to 200 million pixels.

## Loading media in clients

- **Use the smallest variant that covers the drawn size** × the device pixel
  ratio. Where the browser picks, list medium and large in `srcset` with
  their widths. Use emoji for custom emoji and the thumbnail for avatars.
- **Read the content type, not the URL.** A variant URL can return the
  original's bytes, for example a GIF from `.emoji.webp`.
- **Fall back to the original** when a variant returns 404. Relays without
  variants still serve the thumbnail and the original.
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

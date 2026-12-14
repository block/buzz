//! Image variants: smaller copies of an uploaded image, read at
//! `{sha256}.{name}.{ext}`. See `docs/media-handling.md` for the rules.

use std::io::Cursor;

use image::codecs::gif::GifDecoder;
use image::codecs::png::PngDecoder;
use image::codecs::webp::WebPDecoder;
use image::metadata::LoopCount;
use image::{
    AnimationDecoder, DynamicImage, Frames, ImageDecoder as _, ImageFormat, Limits, RgbaImage,
};

use crate::config::MediaConfig;
use crate::error::MediaError;
use crate::storage::BlobMeta;

/// One stored variant of an image.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Variant {
    pub name: &'static str,
    pub ext: &'static str,
    pub mime: &'static str,
    /// Longest edge in pixels. Images no larger than this are never upscaled.
    pub edge: u32,
}

/// Lossy WebP keeps alpha, so upload descriptors reference it.
pub const WEBP: Variant = Variant {
    name: "thumb",
    ext: "webp",
    mime: "image/webp",
    edge: 320,
};

/// JPEG drops alpha. It stays for clients that derive `{sha256}.thumb.jpg`.
pub const JPEG: Variant = Variant {
    name: "thumb",
    ext: "jpg",
    mime: "image/jpeg",
    edge: 320,
};

/// Custom emoji. Keeps animation.
pub const EMOJI: Variant = Variant {
    name: "emoji",
    ext: "webp",
    mime: "image/webp",
    edge: 128,
};

/// Timeline images. Animated sources keep their original.
pub const MEDIUM: Variant = Variant {
    name: "medium",
    ext: "webp",
    mime: "image/webp",
    edge: 1280,
};

/// The gallery on high-density screens. Animated sources keep their original.
pub const LARGE: Variant = Variant {
    name: "large",
    ext: "webp",
    mime: "image/webp",
    edge: 2560,
};

/// The thumbnail formats written for every image.
pub const THUMBS: [Variant; 2] = [WEBP, JPEG];

/// Every variant a `/media/` path can name.
pub const VARIANTS: [Variant; 5] = [WEBP, JPEG, EMOJI, MEDIUM, LARGE];

/// Variants written together, in the order they were made.
pub type VariantBytes = Vec<(Variant, Vec<u8>)>;

/// libwebp quality: ~13 KB for a 320px transparent avatar, about JPEG's size.
const WEBP_QUALITY: f32 = 80.0;

/// Large is opened to look closely, so it gets a little more detail.
const LARGE_QUALITY: f32 = 82.0;

/// How much of an animation an emoji build takes before settling for a still
/// of its first frame. A small file can expand past either limit, so file size
/// is no guide.
#[derive(Clone, Copy)]
struct FrameCap {
    /// Decoded pixels across all frames (width × height × frames).
    pixels: u64,
    frames: usize,
}

/// 200 M pixels bound decoding at about 1.5 s. Each frame costs about 2 ms to
/// encode at 128 px, so 500 frames bound encoding near 1 s and the resized
/// frames held for it at 32 MB.
const EMOJI_CAP: FrameCap = FrameCap {
    pixels: 200_000_000,
    frames: 500,
};

impl FrameCap {
    /// Counts one more frame of `pixels`; false once the animation exceeds
    /// the cap.
    fn take(&mut self, pixels: u64) -> bool {
        match (self.pixels.checked_sub(pixels), self.frames.checked_sub(1)) {
            (Some(pixels), Some(frames)) => {
                *self = Self { pixels, frames };
                true
            }
            _ => false,
        }
    }
}

impl Variant {
    /// Storage key and `/media/` path segment for `sha256`'s variant.
    pub fn key(self, sha256: &str) -> String {
        format!("{sha256}.{}.{}", self.name, self.ext)
    }

    /// Split `{sha256}.{name}.{ext}` into its (unvalidated) hash and variant.
    pub fn parse(path: &str) -> Option<(&str, Variant)> {
        let (sha256, rest) = path.split_once('.')?;
        let (name, ext) = rest.split_once('.')?;
        VARIANTS
            .into_iter()
            .find(|v| v.name == name && v.ext == ext)
            .map(|v| (sha256, v))
    }

    pub fn is_thumb(self) -> bool {
        self.name == WEBP.name
    }

    /// Whether an animated source keeps its original instead of this variant.
    pub fn serves_original_for_animation(self) -> bool {
        matches!(self, MEDIUM | LARGE)
    }

    /// Whether an image of `dim` ("WxH") already fits this variant. Unknown
    /// dimensions never fit, so the image is decoded to find out.
    pub fn fits(self, dim: &str) -> bool {
        dim.split_once('x')
            .and_then(|(w, h)| Some(w.parse::<u32>().ok()?.max(h.parse().ok()?)))
            .is_some_and(|long| long <= self.edge)
    }
}

/// Whether `bytes` may hold more than one frame, judged from the header only.
/// Every GIF counts: a still GIF photo is rare, and keeps its original.
pub fn is_animated(bytes: &[u8], mime: &str) -> bool {
    match mime {
        "image/gif" => true,
        // VP8X chunk at 12, flags byte at 20, animation bit 0x02.
        "image/webp" => {
            bytes.get(12..16) == Some(b"VP8X") && bytes.get(20).is_some_and(|f| f & 2 != 0)
        }
        "image/png" => is_apng(bytes),
        _ => false,
    }
}

/// An APNG declares its animation in an `acTL` chunk before the first `IDAT`.
/// A prefix that ends before either counts as a still.
fn is_apng(bytes: &[u8]) -> bool {
    let mut at = 8; // past the signature
    while let Some(header) = bytes.get(at..).and_then(|rest| rest.get(..8)) {
        match &header[4..] {
            b"acTL" => return true,
            b"IDAT" => return false,
            _ => {}
        }
        let len = u32::from_be_bytes([header[0], header[1], header[2], header[3]]);
        at = at.saturating_add(12 + len as usize);
    }
    false
}

/// What an upload is for, from the `usage` tag of its Blossom auth event
/// (docs/nips/NIP-B7-labels.md).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Usage {
    Emoji,
    Attachment,
    Avatar,
}

impl Usage {
    /// The value of the event's one `usage` tag. None when the tag is
    /// missing, repeated or unknown, so new values don't break older relays.
    pub fn from_auth(event: &nostr::Event) -> Option<Self> {
        let mut values = event
            .tags
            .iter()
            .filter(|tag| tag.kind().to_string() == "usage")
            .map(|tag| tag.content());
        let value = values.next()??;
        if values.next().is_some() {
            return None;
        }
        match value {
            "emoji" => Some(Self::Emoji),
            "attachment" => Some(Self::Attachment),
            "avatar" => Some(Self::Avatar),
            _ => None,
        }
    }

    /// The `usage` label of `buzz_media_upload_usage_total` for an upload's auth
    /// event: its usage, `none` without a `usage` tag, or `unknown`.
    pub fn label(event: &nostr::Event) -> &'static str {
        match Self::from_auth(event) {
            Some(Self::Emoji) => "emoji",
            Some(Self::Attachment) => "attachment",
            Some(Self::Avatar) => "avatar",
            None if event
                .tags
                .iter()
                .any(|tag| tag.kind().to_string() == "usage") =>
            {
                "unknown"
            }
            None => "none",
        }
    }
}

/// The variant an upload builds after it responds, for how it will be used,
/// if the image is bigger than the variant's edge. Without a hint nothing is
/// built: only clients that send one read medium.
pub fn upload_variant(bytes: &[u8], mime: &str, usage: Option<Usage>) -> Option<Variant> {
    let variant = match usage? {
        Usage::Emoji => EMOJI,
        // Medium and large serve an animation's original.
        Usage::Attachment if is_animated(bytes, mime) => return None,
        Usage::Attachment => MEDIUM,
        // An avatar is drawn from its thumbnail.
        Usage::Avatar => return None,
    };
    let size = imagesize::blob_size(bytes).ok()?;
    (size.width.max(size.height) > variant.edge as usize).then_some(variant)
}

/// Generate an image's metadata and its thumbnails, the variants stored at
/// upload.
///
/// Returns no variants for non-images. Caller handles S3 writes after
/// `spawn_blocking` returns.
pub fn generate_image_metadata_sync(
    config: &MediaConfig,
    sha256: &str,
    bytes: &[u8],
    mime: &str,
    ext: &str,
) -> Result<(BlobMeta, VariantBytes), MediaError> {
    generate_upload_sync(config, sha256, bytes, mime, ext, false)
        .map(|(meta, thumbs, _)| (meta, thumbs))
}

/// [`generate_image_metadata_sync`], also returning the decoded image when
/// `keep` is set, so a variant can be built from it with [`still_variant`].
pub fn generate_upload_sync(
    config: &MediaConfig,
    sha256: &str,
    bytes: &[u8],
    mime: &str,
    ext: &str,
    keep: bool,
) -> Result<(BlobMeta, VariantBytes, Option<DynamicImage>), MediaError> {
    if !mime.starts_with("image/") {
        return Ok((BlobMeta::default(), Vec::new(), None));
    }

    crate::validation::check_image_pixels(bytes)?;
    let img = decode_upright(bytes)?;
    let (w, h) = (img.width(), img.height());

    // From the full decode, even when a medium copy will be made: shrinking
    // that copy again loses fine detail at some sizes, since each shrink
    // averages whole pixels.
    let thumb = shrink(&img, WEBP.edge);
    let img = keep.then_some(img);

    let rgba = thumb.to_rgba8();
    let webp = encode_webp(&rgba, WEBP_QUALITY)?;
    let mut jpeg = Vec::new();
    thumb.write_to(&mut Cursor::new(&mut jpeg), ImageFormat::Jpeg)?;

    // Blurhash from thumbnail (faster than full image)
    let bh =
        blurhash::encode(4, 3, thumb.width(), thumb.height(), rgba.as_raw()).unwrap_or_default();

    Ok((
        BlobMeta {
            dim: format!("{w}x{h}"),
            blurhash: bh,
            thumb_url: format!("{}/{}", config.public_base_url, WEBP.key(sha256)),
            ext: ext.to_string(),
            mime_type: mime.to_string(),
            size: bytes.len() as u64,
            ..BlobMeta::default() // uploaded_at set by caller (process_upload)
        },
        vec![(WEBP, webp), (JPEG, jpeg)],
        img,
    ))
}

/// Build `variant` (emoji, medium or large) of an image bigger than its edge.
/// An animated emoji within [`EMOJI_CAP`] stays animated; everything else is a
/// still of the first frame.
pub fn generate_variant_sync(
    bytes: &[u8],
    mime: &str,
    variant: Variant,
) -> Result<Vec<u8>, MediaError> {
    crate::validation::check_image_pixels(bytes)?;
    if variant == EMOJI && is_animated(bytes, mime) {
        // An animation that fails partway still has a usable first frame.
        if let Ok(Some(webp)) = animated_emoji(bytes, mime, EMOJI_CAP) {
            return Ok(webp);
        }
    }
    still_variant(decode_upright(bytes)?, variant)
}

/// Build a still `variant` from a decoded image bigger than its edge.
pub fn still_variant(img: DynamicImage, variant: Variant) -> Result<Vec<u8>, MediaError> {
    let quality = if variant == LARGE {
        LARGE_QUALITY
    } else {
        WEBP_QUALITY
    };
    // Neither the full-size decode nor the resized copy is alive while the
    // encoder runs.
    let rgba = shrink(&img, variant.edge).to_rgba8();
    drop(img);
    encode_webp(&rgba, quality)
}

/// `None` for a single frame, or when the animation exceeds `cap`.
fn animated_emoji(
    bytes: &[u8],
    mime: &str,
    mut cap: FrameCap,
) -> Result<Option<Vec<u8>>, MediaError> {
    let (frames, loops) = frames(bytes, mime)?;
    let mut resized = Vec::new();
    for frame in frames {
        let frame = frame?;
        let ms = delay_ms(&frame, mime);
        let canvas = frame.into_buffer();
        if !cap.take(u64::from(canvas.width()) * u64::from(canvas.height())) {
            return Ok(None);
        }
        resized.push((shrink_rgba(canvas, EMOJI.edge), ms));
    }
    if resized.len() < 2 {
        return Ok(None);
    }
    let loop_count = match loops {
        LoopCount::Infinite => 0,
        LoopCount::Finite(n) => i32::try_from(n.get()).unwrap_or(0),
    };
    crate::animated_webp::encode(&resized, loop_count, WEBP_QUALITY).map(Some)
}

fn frames<'a>(bytes: &'a [u8], mime: &str) -> Result<(Frames<'a>, LoopCount), MediaError> {
    fn split<'a>(decoder: impl AnimationDecoder<'a>) -> (Frames<'a>, LoopCount) {
        let loops = decoder.loop_count();
        (decoder.into_frames(), loops)
    }
    let cursor = Cursor::new(bytes);
    Ok(match mime {
        "image/gif" => {
            // GifDecoder allocates each frame at its declared size before
            // compositing it onto the canvas, and a frame can claim up to
            // 65535 × 65535 inside a canvas that passed the pixel check. WebP
            // and APNG decoders already refuse frames outside their canvas.
            let mut decoder = GifDecoder::new(cursor)?;
            let (width, height) = decoder.dimensions();
            let mut limits = Limits::default();
            limits.max_image_width = Some(width);
            limits.max_image_height = Some(height);
            decoder.set_limits(limits)?;
            split(decoder)
        }
        "image/png" => split(PngDecoder::new(cursor)?.apng()?),
        _ => split(WebPDecoder::new(cursor)?),
    })
}

/// How long `frame` shows, in milliseconds. Browsers play GIF delays of 10 ms
/// or less at 100 ms; WebP has no such rule, so the speed people saw is kept.
fn delay_ms(frame: &image::Frame, mime: &str) -> u32 {
    let (numer, denom) = frame.delay().numer_denom_ms();
    let ms = numer / denom.max(1);
    if mime == "image/gif" && ms <= 10 {
        100
    } else {
        ms
    }
}

/// Decode, applying the EXIF orientation. Decoders return pixels as stored, so
/// a camera photo tagged with an orientation would give sideways variants,
/// blurhash and `dim`, while clients display the original upright. An
/// unreadable tag leaves the pixels as stored.
fn decode_upright(bytes: &[u8]) -> Result<DynamicImage, MediaError> {
    let mut decoder = image::ImageReader::new(Cursor::new(bytes))
        .with_guessed_format()
        .map_err(image::ImageError::IoError)?
        .into_decoder()?;
    let orientation = decoder
        .orientation()
        .unwrap_or(image::metadata::Orientation::NoTransforms);
    let mut img = DynamicImage::from_decoder(decoder)?;
    img.apply_orientation(orientation);
    Ok(img)
}

/// Fit within `edge`, never upscaling.
fn shrink(img: &DynamicImage, edge: u32) -> DynamicImage {
    if img.width().max(img.height()) > edge {
        img.thumbnail(edge, edge)
    } else {
        img.clone()
    }
}

fn shrink_rgba(img: RgbaImage, edge: u32) -> RgbaImage {
    let (w, h) = img.dimensions();
    if w.max(h) <= edge {
        return img;
    }
    let scale = f64::from(edge) / f64::from(w.max(h));
    let size = |n: u32| ((f64::from(n) * scale).round() as u32).max(1);
    image::imageops::thumbnail(&img, size(w), size(h))
}

fn encode_webp(rgba: &RgbaImage, quality: f32) -> Result<Vec<u8>, MediaError> {
    Ok(webp::Encoder::from_rgba(rgba, rgba.width(), rgba.height())
        .encode_simple(false, quality)
        .map_err(|_| MediaError::Internal)?
        .to_vec())
}

#[cfg(test)]
mod tests {
    use super::*;
    use image::codecs::gif::{GifEncoder, Repeat};
    use image::{Delay, Frame, Rgba};

    fn config() -> MediaConfig {
        MediaConfig {
            s3_endpoint: String::new(),
            s3_access_key: String::new(),
            s3_secret_key: String::new(),
            s3_bucket: String::new(),
            s3_region: "us-east-1".to_string(),
            s3_addressing_style: crate::config::S3AddressingStyle::Path,
            max_image_bytes: 50 * 1024 * 1024,
            max_gif_bytes: 10 * 1024 * 1024,
            max_video_bytes: 524_288_000,
            max_video_duration_secs: 1800,
            max_file_bytes: 104_857_600,
            public_base_url: "https://media.example.org".to_string(),
            upload_records_enabled: false,
            upload_ip_header: None,
            upload_port_header: None,
        }
    }

    fn still(width: u32, height: u32, format: ImageFormat) -> Vec<u8> {
        let img = RgbaImage::from_fn(width, height, |x, y| Rgba([x as u8, y as u8, 90, 255]));
        let mut bytes = Vec::new();
        DynamicImage::ImageRgba8(img)
            .to_rgb8()
            .write_to(&mut Cursor::new(&mut bytes), format)
            .unwrap();
        bytes
    }

    /// A looping GIF whose frames last `delays` milliseconds.
    #[test]
    fn a_gif_frame_larger_than_its_canvas_is_refused_and_the_emoji_is_a_still() {
        let mut bytes = Vec::new();
        {
            // The encoder sizes the canvas from the first frame.
            let mut encoder = GifEncoder::new(&mut bytes);
            for size in [129, 600] {
                let img = RgbaImage::from_pixel(size, size, Rgba([255, 0, 0, 255]));
                let delay = Delay::from_numer_denom_ms(50, 1);
                encoder
                    .encode_frame(Frame::from_parts(img, 0, 0, delay))
                    .unwrap();
            }
        }
        let (mut decoded, _) = frames(&bytes, "image/gif").unwrap();
        assert!(decoded.next().unwrap().is_ok());
        assert!(matches!(
            decoded.next().unwrap(),
            Err(image::ImageError::Limits(_))
        ));
        let webp = generate_variant_sync(&bytes, "image/gif", EMOJI).unwrap();
        assert!(!is_animated(&webp, "image/webp"));
    }

    #[test]
    fn usage_is_read_from_one_known_usage_tag() {
        let keys = nostr::Keys::generate();
        let usage = |tags: &[&[&str]]| {
            let tags = tags
                .iter()
                .map(|t| nostr::Tag::parse(t.iter().copied()).unwrap());
            let event = nostr::EventBuilder::new(nostr::Kind::from(24242), "Upload")
                .tags(tags)
                .sign_with_keys(&keys)
                .unwrap();
            (Usage::from_auth(&event), Usage::label(&event))
        };
        assert_eq!(
            usage(&[&["t", "upload"], &["usage", "emoji"]]),
            (Some(Usage::Emoji), "emoji")
        );
        assert_eq!(
            usage(&[&["usage", "attachment"]]),
            (Some(Usage::Attachment), "attachment")
        );
        assert_eq!(
            usage(&[&["usage", "avatar"]]),
            (Some(Usage::Avatar), "avatar")
        );
        assert_eq!(usage(&[&["t", "upload"]]), (None, "none"), "missing");
        assert_eq!(usage(&[&["usage", "banner"]]), (None, "unknown"), "unknown");
        assert_eq!(usage(&[&["usage"]]), (None, "unknown"), "valueless");
        assert_eq!(
            usage(&[&["usage", "emoji"], &["usage", "avatar"]]),
            (None, "unknown"),
            "repeated"
        );
    }

    fn gif(size: u32, delays: &[u32]) -> Vec<u8> {
        let mut bytes = Vec::new();
        {
            let mut encoder = GifEncoder::new(&mut bytes);
            encoder.set_repeat(Repeat::Infinite).unwrap();
            for (i, ms) in delays.iter().enumerate() {
                let shade = (i * 60) as u8;
                let img = RgbaImage::from_fn(size, size, |x, _| {
                    Rgba(if x < size / 2 {
                        [shade, 0, 0, 255]
                    } else {
                        [0, 0, 0, 0]
                    })
                });
                let delay = Delay::from_numer_denom_ms(*ms, 1);
                encoder
                    .encode_frame(Frame::from_parts(img, 0, 0, delay))
                    .unwrap();
            }
        }
        bytes
    }

    /// A looping APNG whose frames last `delays` milliseconds.
    fn apng(size: u32, delays: &[u16]) -> Vec<u8> {
        let mut bytes = Vec::new();
        let mut encoder = png::Encoder::new(&mut bytes, size, size);
        encoder.set_color(png::ColorType::Rgba);
        encoder.set_animated(delays.len() as u32, 0).unwrap();
        let mut writer = encoder.write_header().unwrap();
        for (i, ms) in delays.iter().enumerate() {
            let shade = (i * 60) as u8;
            let pixels = [shade, 0, 0, 255].repeat((size * size) as usize);
            writer.set_frame_delay(*ms, 1000).unwrap();
            writer.write_image_data(&pixels).unwrap();
        }
        writer.finish().unwrap();
        bytes
    }

    fn sizes(variants: &VariantBytes) -> Vec<(&str, &str, (u32, u32))> {
        variants
            .iter()
            .map(|(v, bytes)| {
                let img = image::load_from_memory(bytes).unwrap();
                (v.name, v.ext, (img.width(), img.height()))
            })
            .collect()
    }

    /// Frame durations of an animated WebP and its loop count.
    fn webp_frames(bytes: &[u8]) -> (Vec<u32>, LoopCount) {
        let decoder = WebPDecoder::new(Cursor::new(bytes)).unwrap();
        let loops = decoder.loop_count();
        let delays = decoder
            .into_frames()
            .map(|f| {
                let (n, d) = f.unwrap().delay().numer_denom_ms();
                n / d
            })
            .collect();
        (delays, loops)
    }

    #[test]
    fn variant_paths_round_trip_and_unknown_names_are_rejected() {
        let sha = "a".repeat(64);
        for variant in VARIANTS {
            assert_eq!(
                Variant::parse(&variant.key(&sha)),
                Some((sha.as_str(), variant))
            );
        }
        for path in ["small.webp", "emoji.jpg", "medium", "thumb.png"] {
            assert_eq!(Variant::parse(&format!("{sha}.{path}")), None, "{path}");
        }
    }

    #[test]
    fn an_upload_stores_only_its_thumbnails_within_their_edge() {
        let bytes = still(3000, 2000, ImageFormat::Jpeg);
        let (meta, variants) =
            generate_image_metadata_sync(&config(), &"a".repeat(64), &bytes, "image/jpeg", "jpg")
                .unwrap();
        assert_eq!(meta.dim, "3000x2000");
        assert_eq!(
            sizes(&variants),
            [("thumb", "webp", (320, 213)), ("thumb", "jpg", (320, 213))]
        );
    }

    /// Fine detail that shows where a resize misplaces pixels: text-like
    /// strokes, noise, rings that tighten toward the edge, and hard edges.
    fn detailed(width: u32, height: u32) -> Vec<u8> {
        let noise = |x: u32, y: u32| {
            let h = x.wrapping_mul(0x9E37_79B9) ^ y.wrapping_mul(0x85EB_CA6B);
            (h ^ (h >> 15)).wrapping_mul(0x2C1B_3C6D) >> 24
        };
        let img = image::RgbImage::from_fn(width, height, |x, y| {
            let (u, v) = (x * 2 / width, y * 2 / height);
            image::Rgb(match (u, v) {
                (0, 0) => {
                    let glyph = noise(x / 10, y / 16);
                    let (gx, gy) = (x % 10, y % 16);
                    let ink = (glyph & 1 != 0 && gx < 3)
                        || (glyph & 2 != 0 && gy < 2)
                        || (glyph & 4 != 0 && (7..9).contains(&gx))
                        || (glyph & 8 != 0 && (8..10).contains(&gy));
                    if ink && gy < 13 {
                        [20, 20, 30]
                    } else {
                        [250, 248, 240]
                    }
                }
                (1, 0) => {
                    let n = noise(x, y) as u8;
                    [n / 2, n / 3 + 80, 200 - n / 2]
                }
                (0, 1) => {
                    let (dx, dy) = (f64::from(x), f64::from(y - height / 2));
                    let ring = 127.5 + 127.5 * ((dx * dx + dy * dy) * 0.0009).sin();
                    [ring as u8; 3]
                }
                _ => {
                    let (cx, cy) = (x % 300, y % 300);
                    let inside = cx.abs_diff(150).pow(2) + cy.abs_diff(150).pow(2) < 100 * 100;
                    if inside {
                        [230, 30, 40]
                    } else {
                        [(x / 37 * 53 % 256) as u8, (y % 256) as u8, 120]
                    }
                }
            })
        });
        let mut bytes = Vec::new();
        img.write_to(&mut Cursor::new(&mut bytes), ImageFormat::Jpeg)
            .unwrap();
        bytes
    }

    /// At this size, a thumbnail shrunk from the 1280 copy differs from one
    /// shrunk from the full image by up to 31 levels a channel (PSNR 32 dB).
    #[test]
    fn an_upload_thumbnail_comes_from_the_full_image_and_its_medium_matches_a_build_on_request() {
        let bytes = detailed(2000, 1500);
        let (_, thumbs, decoded) = generate_upload_sync(
            &config(),
            &"a".repeat(64),
            &bytes,
            "image/jpeg",
            "jpg",
            true,
        )
        .unwrap();
        let direct = shrink(&decode_upright(&bytes).unwrap(), WEBP.edge).to_rgba8();
        assert_eq!(
            thumbs[0],
            (WEBP, encode_webp(&direct, WEBP_QUALITY).unwrap())
        );
        let medium = still_variant(decoded.expect("kept decode"), MEDIUM).unwrap();
        assert!(
            medium == generate_variant_sync(&bytes, "image/jpeg", MEDIUM).unwrap(),
            "medium differs from a build on request"
        );
    }

    #[test]
    fn an_upload_builds_the_variant_its_usage_reads_when_bigger() {
        use Usage::{Attachment, Avatar, Emoji};
        let photo = still(1281, 40, ImageFormat::Png);
        let cases = [
            (&photo, "image/png", Some(Attachment), Some(MEDIUM)),
            (&photo, "image/png", Some(Emoji), Some(EMOJI)),
            (&photo, "image/png", Some(Avatar), None),
            (&photo, "image/png", None, None),
            (
                &still(1280, 1280, ImageFormat::Jpeg),
                "image/jpeg",
                Some(Attachment),
                None,
            ),
            (&gif(1281, &[50, 50]), "image/gif", Some(Attachment), None),
            (&gif(129, &[50, 50]), "image/gif", Some(Emoji), Some(EMOJI)),
            (&gif(129, &[50, 50]), "image/gif", None, None),
            (&gif(128, &[50, 50]), "image/gif", Some(Emoji), None),
            (&apng(1281, &[40, 80]), "image/png", Some(Attachment), None),
        ];
        for (i, (bytes, mime, usage, want)) in cases.into_iter().enumerate() {
            assert_eq!(upload_variant(bytes, mime, usage), want, "case {i}");
        }
    }

    #[test]
    fn a_thumbnail_is_never_bigger_than_the_image() {
        let bytes = still(100, 60, ImageFormat::Png);
        let (_, variants) =
            generate_image_metadata_sync(&config(), &"a".repeat(64), &bytes, "image/png", "png")
                .unwrap();
        assert_eq!(
            sizes(&variants),
            [("thumb", "webp", (100, 60)), ("thumb", "jpg", (100, 60))]
        );
    }

    #[test]
    fn medium_and_large_fit_their_edge() {
        let bytes = still(3000, 2000, ImageFormat::Jpeg);
        for (variant, size) in [(MEDIUM, (1280, 853)), (LARGE, (2560, 1707))] {
            let webp = generate_variant_sync(&bytes, "image/jpeg", variant).unwrap();
            let img = image::load_from_memory(&webp).unwrap();
            assert_eq!((img.width(), img.height()), size, "{}", variant.name);
        }
    }

    #[test]
    fn an_animated_emoji_keeps_its_frames_timing_and_loop() {
        // Browsers play a 0 ms GIF frame at 100 ms, and the last frame holds.
        let webp = generate_variant_sync(&gif(512, &[0, 50, 1500]), "image/gif", EMOJI).unwrap();
        assert!(is_animated(&webp, "image/webp"));
        let img = image::load_from_memory(&webp).unwrap();
        assert_eq!((img.width(), img.height()), (128, 128));
        let (delays, loops) = webp_frames(&webp);
        assert_eq!(delays, [100, 50, 1500]);
        assert!(matches!(loops, LoopCount::Infinite));
    }

    #[test]
    fn an_animation_over_the_pixel_or_frame_cap_becomes_a_still_emoji() {
        let bytes = gif(512, &[50, 50, 50]);
        let animated = |pixels, frames| {
            animated_emoji(&bytes, "image/gif", FrameCap { pixels, frames })
                .unwrap()
                .is_some()
        };
        let pixels = 512 * 512 * 3;
        assert!(animated(pixels, 3));
        assert!(!animated(pixels - 1, 3));
        assert!(!animated(pixels, 2));
    }

    #[test]
    fn an_emoji_over_500_frames_is_a_still() {
        let webp = generate_variant_sync(&gif(129, &[50; 501]), "image/gif", EMOJI).unwrap();
        assert!(!is_animated(&webp, "image/webp"));
    }

    #[test]
    fn an_animation_that_fails_partway_becomes_a_still_emoji() {
        let mut bytes = gif(256, &[50, 50, 50]);
        bytes.truncate(bytes.len() - 20);
        let webp = generate_variant_sync(&bytes, "image/gif", EMOJI).unwrap();
        assert!(!is_animated(&webp, "image/webp"));
        let img = image::load_from_memory(&webp).unwrap();
        assert_eq!((img.width(), img.height()), (128, 128));
    }

    #[test]
    fn an_animated_png_emoji_keeps_its_frames() {
        let bytes = apng(256, &[40, 80, 120]);
        assert!(is_animated(&bytes, "image/png"));
        let webp = generate_variant_sync(&bytes, "image/png", EMOJI).unwrap();
        let (delays, loops) = webp_frames(&webp);
        assert_eq!(delays, [40, 80, 120]);
        assert!(matches!(loops, LoopCount::Infinite));
    }

    #[test]
    fn a_png_is_animated_only_with_actl_before_its_image_data() {
        let chunk = |kind: &[u8], len: u32| {
            [&len.to_be_bytes()[..], kind, &vec![0; len as usize + 4]].concat()
        };
        let png = |chunks: &[Vec<u8>]| [b"\x89PNG\r\n\x1a\n".to_vec(), chunks.concat()].concat();
        let (ihdr, actl, idat) = (chunk(b"IHDR", 13), chunk(b"acTL", 8), chunk(b"IDAT", 2));
        let text = chunk(b"tEXt", 3000);
        assert!(is_animated(
            &png(&[ihdr.clone(), text.clone(), actl.clone(), idat.clone()]),
            "image/png"
        ));
        assert!(!is_animated(
            &png(&[ihdr.clone(), idat.clone(), actl.clone()]),
            "image/png"
        ));
        assert!(!is_animated(&png(&[ihdr.clone(), text])[..64], "image/png"));
        assert!(!is_animated(&still(64, 64, ImageFormat::Png), "image/png"));
    }

    #[test]
    fn a_still_emoji_is_a_128_webp() {
        let webp =
            generate_variant_sync(&still(512, 256, ImageFormat::Png), "image/png", EMOJI).unwrap();
        assert!(!is_animated(&webp, "image/webp"));
        let img = image::load_from_memory(&webp).unwrap();
        assert_eq!((img.width(), img.height()), (128, 64));
    }

    #[test]
    fn variant_fits_reads_recorded_dimensions() {
        assert!(EMOJI.fits("128x40"));
        assert!(!EMOJI.fits("129x40"));
        assert!(!MEDIUM.fits(""));
        assert!(!MEDIUM.fits("axb"));
    }
}

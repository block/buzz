//! Image variants: smaller copies of an uploaded image, read at
//! `{sha256}.{name}.{ext}`. See `docs/media-handling.md` for the rules.

use std::io::Cursor;

use image::codecs::gif::GifDecoder;
use image::codecs::webp::WebPDecoder;
use image::metadata::LoopCount;
use image::{AnimationDecoder, DynamicImage, ImageDecoder as _, ImageFormat, RgbaImage};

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

/// Custom emoji. Keeps animation, and is built only when first requested.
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

/// Variants written alongside an image, in the order they were made.
pub type VariantBytes = Vec<(Variant, Vec<u8>)>;

/// libwebp quality: ~13 KB for a 320px transparent avatar, about JPEG's size.
const WEBP_QUALITY: f32 = 80.0;

/// Large is opened to look closely, so it gets a little more detail.
const LARGE_QUALITY: f32 = 82.0;

/// Decoded pixels (width × height × frames) an animated emoji may span before
/// it is served as a still. Bounds decode time at about 1.5 s; a small file
/// can still expand to this many pixels, so file size is no guide.
const EMOJI_MAX_FRAME_PIXELS: u64 = 200_000_000;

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
        _ => false,
    }
}

/// Generate an image's metadata and the variants stored at upload: the
/// thumbnails, and medium and large for stills bigger than them.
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
    if !mime.starts_with("image/") {
        return Ok((BlobMeta::default(), Vec::new()));
    }

    crate::validation::check_image_pixels(bytes)?;
    let img = decode_upright(bytes)?;
    let (w, h) = (img.width(), img.height());

    // Each step shrinks the previous one, so the full-size image is resized once.
    let mut variants = Vec::new();
    let mut smallest: Option<DynamicImage> = None;
    if !is_animated(bytes, mime) {
        for (variant, quality) in [(LARGE, LARGE_QUALITY), (MEDIUM, WEBP_QUALITY)] {
            let source = smallest.as_ref().unwrap_or(&img);
            if source.width().max(source.height()) > variant.edge {
                let resized = source.thumbnail(variant.edge, variant.edge);
                variants.push((variant, encode_webp(&resized, quality)?));
                smallest = Some(resized);
            }
        }
    }
    let thumb = shrink(smallest.as_ref().unwrap_or(&img), WEBP.edge);
    let rgba = thumb.to_rgba8();
    variants.push((WEBP, encode_webp(&thumb, WEBP_QUALITY)?));
    let mut jpeg = Vec::new();
    thumb.write_to(&mut Cursor::new(&mut jpeg), ImageFormat::Jpeg)?;
    variants.push((JPEG, jpeg));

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
        variants,
    ))
}

/// Build the emoji variant of an image bigger than [`EMOJI`]'s edge: an
/// animated WebP for an animation within [`EMOJI_MAX_FRAME_PIXELS`], else a
/// still of its first frame.
pub fn generate_emoji_sync(bytes: &[u8], mime: &str) -> Result<Vec<u8>, MediaError> {
    crate::validation::check_image_pixels(bytes)?;
    if is_animated(bytes, mime) {
        if let Some(webp) = animated_emoji(bytes, mime, EMOJI_MAX_FRAME_PIXELS)? {
            return Ok(webp);
        }
    }
    encode_webp(&shrink(&decode_upright(bytes)?, EMOJI.edge), WEBP_QUALITY)
}

/// `None` for a single frame, or when the frames exceed the pixel cap.
fn animated_emoji(
    bytes: &[u8],
    mime: &str,
    max_pixels: u64,
) -> Result<Option<Vec<u8>>, MediaError> {
    let (frames, loops) = if mime == "image/gif" {
        let decoder = GifDecoder::new(Cursor::new(bytes))?;
        let loops = decoder.loop_count();
        (decoder.into_frames(), loops)
    } else {
        let decoder = WebPDecoder::new(Cursor::new(bytes))?;
        let loops = decoder.loop_count();
        (decoder.into_frames(), loops)
    };
    let mut budget = max_pixels;
    let mut resized = Vec::new();
    for frame in frames {
        let frame = frame?;
        let (numer, denom) = frame.delay().numer_denom_ms();
        let mut ms = numer / denom.max(1);
        // Browsers play GIF delays of 10 ms or less at 100 ms; WebP has no
        // such rule, so keep the speed people saw.
        if mime == "image/gif" && ms <= 10 {
            ms = 100;
        }
        let canvas = frame.into_buffer();
        let pixels = u64::from(canvas.width()) * u64::from(canvas.height());
        let Some(left) = budget.checked_sub(pixels) else {
            return Ok(None);
        };
        budget = left;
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

fn encode_webp(img: &DynamicImage, quality: f32) -> Result<Vec<u8>, MediaError> {
    let rgba = img.to_rgba8();
    Ok(webp::Encoder::from_rgba(&rgba, rgba.width(), rgba.height())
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
    fn a_photo_gets_large_medium_and_thumbnails_each_within_its_edge() {
        let bytes = still(3000, 2000, ImageFormat::Jpeg);
        let (meta, variants) =
            generate_image_metadata_sync(&config(), &"a".repeat(64), &bytes, "image/jpeg", "jpg")
                .unwrap();
        assert_eq!(meta.dim, "3000x2000");
        assert_eq!(
            sizes(&variants),
            [
                ("large", "webp", (2560, 1707)),
                ("medium", "webp", (1280, 854)),
                ("thumb", "webp", (320, 214)),
                ("thumb", "jpg", (320, 214)),
            ]
        );
    }

    #[test]
    fn no_variant_is_bigger_than_the_image() {
        for (size, expected) in [
            ((2000, 1000), vec!["medium", "thumb", "thumb"]),
            ((100, 60), vec!["thumb", "thumb"]),
        ] {
            let bytes = still(size.0, size.1, ImageFormat::Png);
            let (_, variants) = generate_image_metadata_sync(
                &config(),
                &"a".repeat(64),
                &bytes,
                "image/png",
                "png",
            )
            .unwrap();
            let found = sizes(&variants);
            assert_eq!(
                found.iter().map(|v| v.0).collect::<Vec<_>>(),
                expected,
                "{size:?}"
            );
            for (name, _, (w, h)) in found {
                assert!(w <= size.0 && h <= size.1, "{size:?}: {name} is {w}x{h}");
            }
        }
    }

    #[test]
    fn an_animation_keeps_its_original_for_medium_and_large() {
        let (_, variants) = generate_image_metadata_sync(
            &config(),
            &"a".repeat(64),
            &gif(1500, &[100, 100]),
            "image/gif",
            "gif",
        )
        .unwrap();
        assert_eq!(
            sizes(&variants),
            [("thumb", "webp", (320, 320)), ("thumb", "jpg", (320, 320))]
        );
    }

    #[test]
    fn an_animated_emoji_keeps_its_frames_timing_and_loop() {
        // Browsers play a 0 ms GIF frame at 100 ms, and the last frame holds.
        let webp = generate_emoji_sync(&gif(512, &[0, 50, 1500]), "image/gif").unwrap();
        assert!(is_animated(&webp, "image/webp"));
        let img = image::load_from_memory(&webp).unwrap();
        assert_eq!((img.width(), img.height()), (128, 128));
        let (delays, loops) = webp_frames(&webp);
        assert_eq!(delays, [100, 50, 1500]);
        assert!(matches!(loops, LoopCount::Infinite));
    }

    #[test]
    fn an_animation_over_the_pixel_cap_becomes_a_still_emoji() {
        let bytes = gif(512, &[50, 50, 50]);
        assert!(animated_emoji(&bytes, "image/gif", 512 * 512 * 3)
            .unwrap()
            .is_some());
        assert!(animated_emoji(&bytes, "image/gif", 512 * 512 * 3 - 1)
            .unwrap()
            .is_none());
    }

    #[test]
    fn a_still_emoji_is_a_128_webp() {
        let webp = generate_emoji_sync(&still(512, 256, ImageFormat::Png), "image/png").unwrap();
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

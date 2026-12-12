//! Animated WebP encoding through libwebp's `WebPAnimEncoder`.
//!
//! The `webp` crate's `AnimEncoder` (0.3) closes the animation with timestamp
//! 0, which libwebp rejects; the crate ignores the error, and the last frame
//! loses its own duration. This calls libwebp directly with the real end time.

use image::RgbaImage;
use libwebp_sys::*;

use crate::error::MediaError;

/// Encode equally sized frames, each with its duration in milliseconds.
/// `loop_count` 0 loops forever. libwebp chooses lossy or lossless per frame.
pub(crate) fn encode(
    frames: &[(RgbaImage, u32)],
    loop_count: i32,
    quality: f32,
) -> Result<Vec<u8>, MediaError> {
    let Some((first, _)) = frames.first() else {
        return Err(MediaError::Internal);
    };
    let encoder = Encoder::new(first.dimensions(), loop_count)?;
    let config = frame_config(quality)?;
    let mut timestamp: i32 = 0;
    for (frame, ms) in frames {
        encoder.add(frame, timestamp, &config)?;
        timestamp = timestamp
            .checked_add(i32::try_from(*ms).map_err(|_| MediaError::Internal)?)
            .ok_or(MediaError::Internal)?;
    }
    encoder.finish(timestamp)
}

// SAFETY, for every block below: each libwebp object starts zeroed, since
// init functions skip padding and reserved fields, and is initialised by its
// own init function before use, frame buffers outlive each call that reads them,
// and every allocation is released on all paths through `Encoder`'s Drop,
// `WebPPictureFree` and `WebPDataClear`.

fn frame_config(quality: f32) -> Result<WebPConfig, MediaError> {
    let mut config = std::mem::MaybeUninit::<WebPConfig>::zeroed();
    // SAFETY: see above.
    unsafe {
        let ok = WebPConfigInitInternal(
            config.as_mut_ptr(),
            WebPPreset::WEBP_PRESET_DEFAULT,
            quality,
            WEBP_ENCODER_ABI_VERSION as _,
        );
        if ok == 0 {
            return Err(MediaError::Internal);
        }
        Ok(config.assume_init())
    }
}

fn to_int(n: u32) -> Result<i32, MediaError> {
    i32::try_from(n).map_err(|_| MediaError::Internal)
}

struct Encoder {
    ptr: *mut WebPAnimEncoder,
    width: i32,
    height: i32,
}

impl Encoder {
    fn new((width, height): (u32, u32), loop_count: i32) -> Result<Self, MediaError> {
        let (width, height) = (to_int(width)?, to_int(height)?);
        let mut options = std::mem::MaybeUninit::<WebPAnimEncoderOptions>::zeroed();
        // SAFETY: see above.
        unsafe {
            if WebPAnimEncoderOptionsInitInternal(options.as_mut_ptr(), WEBP_MUX_ABI_VERSION as _)
                == 0
            {
                return Err(MediaError::Internal);
            }
            let mut options = options.assume_init();
            options.anim_params.loop_count = loop_count;
            options.allow_mixed = 1;
            let ptr =
                WebPAnimEncoderNewInternal(width, height, &options, WEBP_MUX_ABI_VERSION as _);
            if ptr.is_null() {
                return Err(MediaError::Internal);
            }
            Ok(Self { ptr, width, height })
        }
    }

    /// Add `frame`, shown from `timestamp` ms until the next frame's.
    fn add(
        &self,
        frame: &RgbaImage,
        timestamp: i32,
        config: &WebPConfig,
    ) -> Result<(), MediaError> {
        if frame.dimensions() != (self.width as u32, self.height as u32) {
            return Err(MediaError::Internal);
        }
        let mut picture = std::mem::MaybeUninit::<WebPPicture>::zeroed();
        // SAFETY: see above.
        unsafe {
            if WebPPictureInitInternal(picture.as_mut_ptr(), WEBP_ENCODER_ABI_VERSION as _) == 0 {
                return Err(MediaError::Internal);
            }
            let mut picture = picture.assume_init();
            picture.use_argb = 1;
            picture.width = self.width;
            picture.height = self.height;
            let stride = self.width * 4;
            let added = WebPPictureImportRGBA(&mut picture, frame.as_raw().as_ptr(), stride) != 0
                && WebPAnimEncoderAdd(self.ptr, &mut picture, timestamp, config) != 0;
            WebPPictureFree(&mut picture);
            if added {
                Ok(())
            } else {
                Err(MediaError::Internal)
            }
        }
    }

    /// Close the last frame at `end` ms, its real end, and assemble the file.
    fn finish(self, end: i32) -> Result<Vec<u8>, MediaError> {
        let mut data = std::mem::MaybeUninit::<WebPData>::zeroed();
        // SAFETY: see above.
        unsafe {
            if WebPAnimEncoderAdd(self.ptr, std::ptr::null_mut(), end, std::ptr::null()) == 0
                || WebPAnimEncoderAssemble(self.ptr, data.as_mut_ptr()) == 0
            {
                return Err(MediaError::Internal);
            }
            let mut data = data.assume_init();
            let bytes = std::slice::from_raw_parts(data.bytes, data.size).to_vec();
            WebPDataClear(&mut data);
            Ok(bytes)
        }
    }
}

impl Drop for Encoder {
    fn drop(&mut self) {
        // SAFETY: the pointer came from WebPAnimEncoderNewInternal.
        unsafe { WebPAnimEncoderDelete(self.ptr) }
    }
}

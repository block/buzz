package xyz.block.buzz.mobile

import android.graphics.Bitmap
import android.graphics.BitmapFactory
import android.graphics.Canvas
import android.graphics.Paint
import android.graphics.PorterDuff
import android.graphics.PorterDuffXfermode
import android.graphics.Rect
import java.io.ByteArrayOutputStream

/**
 * Makes the sender avatar a push notification shows: a bounded, circular PNG
 * from the bytes of any image Android decodes (PNG, JPEG, WebP, and the first
 * frame of a GIF or animated WebP).
 *
 * Decoding is bounded before any pixels exist: the header says how large the
 * image is, an image over [MAX_SOURCE_PIXELS] is refused, and the decode
 * subsamples so the bitmap never holds much more than [SIZE] pixels a side.
 * Android would also circle-crop a Person icon itself, but not on every
 * version, so the circle is made here and the system's own crop changes
 * nothing.
 */
internal object AvatarThumbnail {
    /** The thumbnail's side. The system scales a Person icon to about 48dp. */
    const val SIZE = 160

    /** The most bytes of source image, as on iOS. */
    const val MAX_SOURCE_BYTES = 2 * 1024 * 1024

    /** The most pixels of source image, as on iOS. */
    const val MAX_SOURCE_PIXELS = 64_000_000L
    private const val MAX_SIDE = 16_384

    /** The PNG for [image], or null when it is not an image this can decode. */
    fun create(image: ByteArray): ByteArray? {
        if (image.isEmpty() || image.size > MAX_SOURCE_BYTES) return null
        val bounds = BitmapFactory.Options().apply { inJustDecodeBounds = true }
        BitmapFactory.decodeByteArray(image, 0, image.size, bounds)
        val sampleSize = sampleSize(bounds.outWidth, bounds.outHeight) ?: return null
        val decoded = BitmapFactory.decodeByteArray(
            image,
            0,
            image.size,
            BitmapFactory.Options().apply {
                inSampleSize = sampleSize
                inPreferredConfig = Bitmap.Config.ARGB_8888
            },
        ) ?: return null
        val circle = try {
            circle(decoded)
        } finally {
            decoded.recycle()
        }
        return try {
            ByteArrayOutputStream().also { circle.compress(Bitmap.CompressFormat.PNG, 100, it) }.toByteArray()
        } finally {
            circle.recycle()
        }
    }

    /**
     * The power of two to subsample an image of this size by so its shorter
     * side stays at least [SIZE], or null when the size is not one to decode.
     */
    fun sampleSize(width: Int, height: Int): Int? {
        if (width <= 0 || height <= 0 || width > MAX_SIDE || height > MAX_SIDE) return null
        if (width.toLong() * height > MAX_SOURCE_PIXELS) return null
        var sample = 1
        while (minOf(width, height) / (sample * 2) >= SIZE) sample *= 2
        return sample
    }

    /** The centered square of [source], scaled down to at most [SIZE] and cut to a circle. */
    private fun circle(source: Bitmap): Bitmap {
        val side = minOf(source.width, source.height)
        val size = minOf(side, SIZE)
        val output = Bitmap.createBitmap(size, size, Bitmap.Config.ARGB_8888)
        val paint = Paint(Paint.ANTI_ALIAS_FLAG).apply { isFilterBitmap = true }
        val canvas = Canvas(output)
        canvas.drawCircle(size / 2f, size / 2f, size / 2f, paint)
        paint.xfermode = PorterDuffXfermode(PorterDuff.Mode.SRC_IN)
        val left = (source.width - side) / 2
        val top = (source.height - side) / 2
        canvas.drawBitmap(source, Rect(left, top, left + side, top + side), Rect(0, 0, size, size), paint)
        return output
    }
}

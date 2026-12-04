package xyz.block.buzz.mobile

import org.junit.Assert.assertEquals
import org.junit.Assert.assertNull
import org.junit.Test

class AvatarThumbnailTest {
    @Test
    fun `decoding subsamples to keep the shorter side at the thumbnail size and refuses what it should not decode`() {
        val size = AvatarThumbnail.SIZE
        val cases = listOf(
            // Already small: decoded whole.
            Triple(size, size, 1),
            Triple(size - 1, 4 * size, 1),
            // The shorter side decides, and never drops below the thumbnail size.
            Triple(size * 2, size * 2, 2),
            Triple(size * 4 - 1, size * 8, 2),
            Triple(size * 4, size * 100, 4),
            Triple(3000, 4000, 16),
        )
        for ((width, height, expected) in cases) {
            assertEquals("${width}x$height", expected, AvatarThumbnail.sampleSize(width, height))
        }
        val refused = listOf(
            // No header: not an image.
            0 to 0,
            -1 to 100,
            // Too many pixels, or a side no decoder should be asked for.
            8001 to 8000,
            16_385 to 16,
            16 to 16_385,
        )
        for ((width, height) in refused) {
            assertNull("${width}x$height", AvatarThumbnail.sampleSize(width, height))
        }
    }
}

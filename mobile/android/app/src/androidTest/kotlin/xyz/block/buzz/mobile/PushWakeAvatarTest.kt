package xyz.block.buzz.mobile

import android.Manifest
import android.graphics.Bitmap
import android.graphics.BitmapFactory
import android.graphics.Color
import android.os.Build
import android.os.SystemClock
import androidx.core.app.NotificationCompat
import androidx.core.app.NotificationManagerCompat
import androidx.test.ext.junit.runners.AndroidJUnit4
import androidx.test.platform.app.InstrumentationRegistry
import org.junit.After
import org.junit.Before
import org.junit.Test
import org.junit.runner.RunWith
import java.io.ByteArrayOutputStream
import kotlin.test.assertEquals
import kotlin.test.assertNotNull
import kotlin.test.assertNull
import kotlin.test.assertTrue
import kotlin.test.fail

/**
 * A sender's avatar on the real platform: the thumbnail made from each image
 * format Dart may hand over, and the notification manager showing it as the
 * sender's icon.
 */
@RunWith(AndroidJUnit4::class)
class PushWakeAvatarTest {
    private val context = InstrumentationRegistry.getInstrumentation().targetContext
    private val manager = NotificationManagerCompat.from(context)
    private val notifier = WakeNotifier(context)

    @Before fun setUp() {
        if (Build.VERSION.SDK_INT >= 33) {
            InstrumentationRegistry.getInstrumentation().uiAutomation
                .grantRuntimePermission(context.packageName, Manifest.permission.POST_NOTIFICATIONS)
        }
        notifier.createChannels()
        manager.cancelAll()
    }

    @After fun tearDown() = manager.cancelAll()

    private fun image(width: Int, height: Int, format: Bitmap.CompressFormat): ByteArray {
        val bitmap = Bitmap.createBitmap(width, height, Bitmap.Config.ARGB_8888).apply { eraseColor(Color.RED) }
        return ByteArrayOutputStream().also { bitmap.compress(format, 100, it) }.toByteArray()
    }

    // Lossless WebP is API 30; the lossy one keeps the red near enough below.
    @Suppress("DEPRECATION")
    private val webp =
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.R) Bitmap.CompressFormat.WEBP_LOSSLESS else Bitmap.CompressFormat.WEBP

    @Test fun thumbnailIsBoundedCircularAndOnlyMadeFromImages() {
        // Every format a profile picture can be, large or small, ends as a PNG
        // no larger than the thumbnail size whose corners are cut away.
        val sources = listOf(
            image(1000, 600, Bitmap.CompressFormat.PNG) to AvatarThumbnail.SIZE,
            image(900, 1500, Bitmap.CompressFormat.JPEG) to AvatarThumbnail.SIZE,
            image(640, 640, webp) to AvatarThumbnail.SIZE,
            image(48, 32, Bitmap.CompressFormat.PNG) to 32,
        )
        for ((source, side) in sources) {
            val png = assertNotNull(AvatarThumbnail.create(source))
            assertTrue(png.size <= 256 * 1024, "${png.size} bytes")
            val thumbnail = assertNotNull(BitmapFactory.decodeByteArray(png, 0, png.size))
            assertEquals(side, thumbnail.width)
            assertEquals(side, thumbnail.height)
            assertEquals(0, Color.alpha(thumbnail.getPixel(0, 0)))
            // JPEG is lossy, so the red is only near.
            val center = thumbnail.getPixel(side / 2, side / 2)
            assertTrue(Color.red(center) > 200 && Color.green(center) < 60 && Color.blue(center) < 60, "center $center")
        }

        // Bytes that are not an image, an empty file and an oversized one make nothing.
        assertNull(AvatarThumbnail.create("not an image".toByteArray()))
        assertNull(AvatarThumbnail.create(ByteArray(0)))
        assertNull(AvatarThumbnail.create(ByteArray(AvatarThumbnail.MAX_SOURCE_BYTES + 1)))
    }

    private fun message(id: String, title: String, avatarKey: String?, conversation: String = title) = WakeNotification(
        eventId = id.repeat(64),
        // The platform ignores a notification with an old time.
        createdAtMillis = System.currentTimeMillis(),
        title = title,
        body = "hello $id",
        conversationId = "community:$conversation",
        conversationTitle = null,
        category = WakeCategory.DIRECT_MESSAGE,
        target = mapOf("communityId" to "community", "channelId" to conversation, "eventId" to id.repeat(64)),
        avatarKey = avatarKey,
    )

    /** Whether each message the conversation shows has a sender icon, once it shows [count]. */
    private fun senderIcons(conversation: String, count: Int): List<Boolean> {
        val deadline = SystemClock.elapsedRealtime() + 5_000
        var seen: List<Boolean>? = null
        while (SystemClock.elapsedRealtime() < deadline) {
            val posted = manager.activeNotifications.firstOrNull { it.tag == "conversation:community:$conversation" }
            if (posted != null) {
                val style = NotificationCompat.MessagingStyle.extractMessagingStyleFromNotification(posted.notification)
                seen = assertNotNull(style).messages.map { it.person!!.icon != null }
                if (seen.size == count) return seen
            }
            Thread.sleep(50)
        }
        fail("Conversation $conversation shows $seen, not $count messages")
    }

    private val avatar by lazy { assertNotNull(AvatarThumbnail.create(image(300, 300, Bitmap.CompressFormat.PNG))) }

    @Test fun senderIconShowsOnceForEachRunOfMessages() {
        notifier.postConversations(
            listOf(
                message("a", "WithAvatar", "community:alice"),
                message("c", "WithAvatar", "community:alice"),
                message("b", "Letter", null),
            ),
            mapOf("community:alice" to avatar),
            silent = false,
        )

        // Android draws a run of one sender's messages with the first one's
        // icon, so only that one carries it.
        assertEquals(listOf(true, false), senderIcons("WithAvatar", 2))
        assertEquals(listOf(false), senderIcons("Letter", 1))

        // A later post keeps one icon per run, the retained ones included.
        notifier.postConversations(
            listOf(message("d", "WithAvatar", "community:alice")),
            emptyMap(),
            silent = true,
        )
        assertEquals(listOf(true, false, false), senderIcons("WithAvatar", 3))
    }

    // SystemUI on Android 17 keeps drawing the letter it drew first for a
    // posted conversation, so this checks what the notification carries.
    @Test fun conversationThatBeganWithTheLetterCarriesTheAvatar() {
        // The sender's avatar wasn't cached for their first message.
        notifier.postConversations(listOf(message("e", "Bob", null)), emptyMap(), silent = false)
        assertEquals(listOf(false), senderIcons("Bob", 1))

        notifier.postConversations(
            listOf(message("f", "Bob", "community:bob")),
            mapOf("community:bob" to avatar),
            silent = false,
        )
        assertEquals(listOf(true, false), senderIcons("Bob", 2))
    }
}

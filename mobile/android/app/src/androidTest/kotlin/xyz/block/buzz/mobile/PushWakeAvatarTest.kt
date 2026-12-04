package xyz.block.buzz.mobile

import android.Manifest
import android.graphics.Bitmap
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
import kotlin.test.fail

/**
 * A sender's avatar on the real platform: the notification manager showing it
 * as the sender's icon.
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

    private fun message(id: String, title: String, senderKey: String?, conversation: String = title) = WakeNotification(
        eventId = id.padEnd(64, '0'),
        // The platform ignores a notification with an old time.
        createdAtMillis = System.currentTimeMillis(),
        title = title,
        body = "hello $id",
        conversationId = "community:$conversation",
        conversationTitle = null,
        category = WakeCategory.DIRECT_MESSAGE,
        target = mapOf("communityId" to "community", "channelId" to conversation, "eventId" to id.padEnd(64, '0')),
        senderKey = senderKey,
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

    private val avatar by lazy { image(160, 160, Bitmap.CompressFormat.PNG) }

    @Test fun senderIconShowsOnceForEachRunOfMessages() {
        notifier.postConversations(
            listOf(
                message("a", "WithAvatar", "community:alice"),
                message("c", "WithAvatar", "community:alice"),
                message("b", "Letter", "community:carol"),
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
        notifier.postConversations(listOf(message("e", "Bob", "community:bob")), emptyMap(), silent = false)
        assertEquals(listOf(false), senderIcons("Bob", 1))

        notifier.postConversations(
            listOf(message("f", "Bob", "community:bob")),
            mapOf("community:bob" to avatar),
            silent = false,
        )
        assertEquals(listOf(true, false), senderIcons("Bob", 2))
    }

    @Test fun sendersWithOneNameKeepTheirOwnPictures() {
        // Two people named Alex in one channel: only the second has an avatar.
        notifier.postConversations(
            listOf(
                message("g", "Alex", "community:alex1", conversation = "Channel"),
                message("h", "Alex", "community:alex2", conversation = "Channel"),
            ),
            mapOf("community:alex2" to avatar),
            silent = false,
        )
        assertEquals(listOf(false, true), senderIcons("Channel", 2))
    }

    @Test fun anAvatarLargerThanTheAppSavesLeavesTheLetter() {
        val side = WakeNotifier.AVATAR_MAX_SIDE
        notifier.postConversations(
            listOf(
                message("k", "Big", "community:big", conversation = "Sizes"),
                message("l", "Fits", "community:fits", conversation = "Sizes"),
            ),
            mapOf(
                "community:big" to image(side + 1, side, Bitmap.CompressFormat.PNG),
                "community:fits" to image(side, side, Bitmap.CompressFormat.PNG),
            ),
            silent = false,
        )
        assertEquals(listOf(false, true), senderIcons("Sizes", 2))
    }

    @Test fun aRunKeepsItsIconWhenItsFirstMessageIsDropped() {
        val max = NotificationCompat.MessagingStyle.MAXIMUM_RETAINED_MESSAGES
        notifier.postConversations(
            (0 until max).map { message("i$it", "Dana", "community:dana") },
            mapOf("community:dana" to avatar),
            silent = false,
        )
        assertEquals(listOf(true) + List(max - 1) { false }, senderIcons("Dana", max))

        // One more drops the message that carried the icon.
        notifier.postConversations(listOf(message("j", "Dana", "community:dana")), emptyMap(), silent = true)
        val deadline = SystemClock.elapsedRealtime() + 5_000
        while (SystemClock.elapsedRealtime() < deadline) {
            val posted = manager.activeNotifications.first { it.tag == "conversation:community:Dana" }
            val style = assertNotNull(NotificationCompat.MessagingStyle.extractMessagingStyleFromNotification(posted.notification))
            if (style.messages.last().text == "hello j") {
                assertEquals(listOf(true) + List(max - 1) { false }, style.messages.map { it.person!!.icon != null })
                return
            }
            Thread.sleep(50)
        }
        fail("The 26th message never posted")
    }
}

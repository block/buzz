package xyz.block.buzz.mobile

import android.app.PendingIntent
import android.content.Context
import android.content.Intent
import android.graphics.Bitmap
import android.graphics.BitmapFactory
import android.net.Uri
import android.os.Bundle
import androidx.core.app.NotificationChannelCompat
import androidx.core.app.NotificationCompat
import androidx.core.app.NotificationManagerCompat
import androidx.core.app.Person
import androidx.core.graphics.drawable.IconCompat

/** Where a notification's tap leads: the arguments of the app's message deep link. */
internal object NotificationOpen {
    const val ACTION = "xyz.block.buzz.mobile.OPEN_NOTIFICATION"
    private const val COMMUNITY_ID = "communityId"
    private const val CHANNEL_ID = "channelId"
    private const val EVENT_ID = "eventId"
    private const val THREAD_ROOT_ID = "threadRootId"

    /**
     * [identity] tells one notification's tap apart from another's: a
     * PendingIntent matches by action, data and component, not by extras, so
     * without it two conversations would share one and open the same target.
     */
    fun intent(context: Context, identity: String, target: Map<String, String>): Intent =
        Intent(context, MainActivity::class.java)
            .setAction(ACTION)
            .setData(Uri.fromParts(IDENTITY_SCHEME, identity, null))
            // A picker or Custom Tab in Buzz's task can sit above MainActivity.
            // These deliver the tap to the running MainActivity's onNewIntent
            // instead of starting a second one, or only raising the task.
            .addFlags(Intent.FLAG_ACTIVITY_CLEAR_TOP or Intent.FLAG_ACTIVITY_SINGLE_TOP)
            .apply { target.forEach { (key, value) -> putExtra(key, value) } }

    private const val IDENTITY_SCHEME = "buzz-notification"

    /** The arguments `buzz/push` hands Dart, or null when [intent] is not a notification tap. */
    fun arguments(intent: Intent?): Map<String, String>? {
        if (intent?.action != ACTION) return null
        return listOf(COMMUNITY_ID, CHANNEL_ID, EVENT_ID, THREAD_ROOT_ID)
            .mapNotNull { key -> intent.getStringExtra(key)?.let { key to it } }
            .toMap()
    }
}

internal enum class WakeCategory(val dartName: String, val channelId: String) {
    DIRECT_MESSAGE("directMessage", "direct_messages"),
    MENTION("mention", "mentions"),
    ;

    companion object {
        fun fromDart(name: Any?): WakeCategory =
            entries.firstOrNull { it.dartName == name }
                ?: throw IllegalArgumentException("Unknown notification category: $name")
    }
}

/** One message a wake found, as Dart's `pushWakeChannelPayload` sends it. */
internal data class WakeNotification(
    val eventId: String,
    val createdAtMillis: Long,
    val title: String,
    val body: String,
    val conversationId: String,
    val conversationTitle: String?,
    val category: WakeCategory,
    val target: Map<String, String>,
    /**
     * The sender, scoped to their community, or null when the wake has none.
     * It keys the sender's `Person`, so two senders with one display name stay
     * apart, and names their avatar among the result's, which Dart sends once
     * per sender however many of their messages it found.
     */
    val senderKey: String? = null,
) {
    companion object {
        fun fromDart(value: Any?): WakeNotification {
            val map = value as? Map<*, *> ?: throw IllegalArgumentException("Not a notification")
            fun text(key: String) =
                map[key] as? String ?: throw IllegalArgumentException("Missing $key")
            val target = map["target"] as? Map<*, *> ?: throw IllegalArgumentException("Missing target")
            return WakeNotification(
                eventId = text("eventId"),
                createdAtMillis = (map["createdAtMillis"] as? Number)?.toLong()
                    ?: throw IllegalArgumentException("Missing createdAtMillis"),
                title = text("title"),
                body = text("body"),
                conversationId = text("conversationId"),
                conversationTitle = map["conversationTitle"] as? String,
                category = WakeCategory.fromDart(map["category"]),
                target = target.entries.associate { (key, value) ->
                    key as String to value as String
                },
                senderKey = map["senderKey"] as? String,
            )
        }
    }
}

/**
 * Posts what a push wake found: one `MessagingStyle` notification per
 * conversation, and the generic one for a wake that found nothing in time.
 */
internal class WakeNotifier(private val context: Context) {
    private val manager = NotificationManagerCompat.from(context)

    companion object {
        const val OTHER_CHANNEL = "other"
        private const val GROUP_KEY = "xyz.block.buzz.mobile.conversations"
        private const val CONVERSATION_ID = 1
        private const val GENERIC_ID = 2
        private const val GENERIC_TAG = "generic"
        private const val EVENT_ID_EXTRA = "eventId"
        private const val LOST_EXTRA = "xyz.block.buzz.mobile.lost"

        /** Side of the avatars the app saves (`pushAvatarThumbnailSize` in Dart). */
        const val AVATAR_MAX_SIDE = 160

        private fun conversationTag(conversationId: String) = "conversation:$conversationId"

        /**
         * The saved avatar [png], or null when it doesn't decode or is larger
         * than the app saves, so a bad file costs the picture, never a full-size
         * decode on the main thread.
         */
        private fun decodeAvatar(png: ByteArray): Bitmap? {
            val bounds = BitmapFactory.Options().apply { inJustDecodeBounds = true }
            BitmapFactory.decodeByteArray(png, 0, png.size, bounds)
            if (bounds.outWidth <= 0 || bounds.outHeight <= 0) return null
            if (bounds.outWidth > AVATAR_MAX_SIDE || bounds.outHeight > AVATAR_MAX_SIDE) return null
            return BitmapFactory.decodeByteArray(png, 0, png.size)
        }
    }

    fun createChannels() {
        fun channel(id: String, name: Int, importance: Int) =
            NotificationChannelCompat.Builder(id, importance)
                .setName(context.getString(name))
                .build()
        manager.createNotificationChannelsCompat(
            listOf(
                channel(
                    WakeCategory.DIRECT_MESSAGE.channelId,
                    R.string.notification_channel_direct_messages,
                    NotificationManagerCompat.IMPORTANCE_HIGH,
                ),
                channel(
                    WakeCategory.MENTION.channelId,
                    R.string.notification_channel_mentions,
                    NotificationManagerCompat.IMPORTANCE_HIGH,
                ),
                channel(
                    OTHER_CHANNEL,
                    R.string.notification_channel_other,
                    NotificationManagerCompat.IMPORTANCE_DEFAULT,
                ),
            ),
        )
    }

    /**
     * Posts each conversation's messages, added to what its notification
     * already shows, with the senders' [avatars] (PNGs by sender key). [silent]
     * keeps them from alerting, for a result that replaces the generic
     * notification, which already did.
     */
    fun postConversations(
        notifications: List<WakeNotification>,
        avatars: Map<String, ByteArray>,
        silent: Boolean,
    ) {
        // Each sender's avatar is decoded once per post, however many messages
        // they sent.
        val icons = mutableMapOf<String, IconCompat?>()
        fun icon(key: String): IconCompat? = icons.getOrPut(key) {
            avatars[key]?.let { png -> decodeAvatar(png)?.let { IconCompat.createWithBitmap(it) } }
        }
        for ((conversationId, messages) in notifications.groupBy { it.conversationId }) {
            val oldestFirst = messages.sortedWith(compareBy({ it.createdAtMillis }, { it.eventId }))
            val newest = oldestFirst.last()
            val tag = conversationTag(conversationId)
            val existing = existingStyle(tag)
            val style = NotificationCompat.MessagingStyle(
                existing?.user ?: Person.Builder().setName(context.getString(R.string.notification_you)).build(),
            )
            // A wake that could not read the channel's name sends none, so
            // keep the one an earlier wake showed. Mentions are in channels and
            // DMs are one to one, whether or not a name arrived.
            style.conversationTitle = newest.conversationTitle ?: existing?.conversationTitle
            style.isGroupConversation = newest.category == WakeCategory.MENTION
            val retained = existing?.messages.orEmpty()
            val shown = retained.mapNotNull { it.extras.getString(EVENT_ID_EXTRA) }.toSet()
            val added = oldestFirst.filter { it.eventId !in shown }.map { message ->
                NotificationCompat.MessagingStyle.Message(message.body, message.createdAtMillis, sender(message))
                    .also { it.extras.putString(EVENT_ID_EXTRA, message.eventId) }
            }
            for (message in withRunIcons(retained + added, ::icon)) style.addMessage(message)
            val tap = PendingIntent.getActivity(
                context,
                0,
                NotificationOpen.intent(context, tag, newest.target),
                PendingIntent.FLAG_UPDATE_CURRENT or PendingIntent.FLAG_IMMUTABLE,
            )
            val notification = NotificationCompat.Builder(context, newest.category.channelId)
                .setSmallIcon(R.drawable.ic_stat_buzz)
                .setStyle(style)
                .setCategory(NotificationCompat.CATEGORY_MESSAGE)
                .setGroup(GROUP_KEY)
                .setWhen(newest.createdAtMillis)
                .setAutoCancel(true)
                .setContentIntent(tap)
                // Only a group's summary alerts, and conversations here have
                // none, so this keeps the notification from alerting.
                .setGroupAlertBehavior(
                    if (silent) NotificationCompat.GROUP_ALERT_SUMMARY else NotificationCompat.GROUP_ALERT_ALL,
                )
                .build()
            AgeRestriction.unlessRestricted { manager.notify(tag, CONVERSATION_ID, notification) }
        }
    }

    /**
     * The message's sender, keyed by their sender key, else by the title. Its
     * icon is set by [withRunIcons].
     */
    private fun sender(message: WakeNotification): Person =
        Person.Builder().setName(message.title).setKey(message.senderKey ?: message.title).build()

    /**
     * [messages] with one icon on the first message of each run of messages
     * from one sender, the one Android draws for the run, and none on the
     * rest, so an update doesn't parcel an icon per retained message. The
     * icon is the sender's newest: from this post's avatars ([icon], by
     * person key), else the one an earlier post gave them, even on a message
     * the style no longer keeps. An avatar that doesn't decode leaves the
     * letter, since the notification must post. A conversation that began
     * with the sender's letter carries their avatar once one arrives, though
     * SystemUI on Android 17 keeps drawing the letter it drew first.
     */
    private fun withRunIcons(
        messages: List<NotificationCompat.MessagingStyle.Message>,
        icon: (String) -> IconCompat?,
    ): List<NotificationCompat.MessagingStyle.Message> {
        // Runs and icons go by the sender's person key. Icons are collected
        // before trimming, so a run whose first message is dropped keeps its
        // icon, and this post's avatar wins over an earlier one.
        val icons = mutableMapOf<String, IconCompat>()
        for (message in messages) {
            val sender = message.person?.key ?: continue
            message.person?.icon?.let { icons[sender] = it }
        }
        for (sender in messages.mapNotNull { it.person?.key }.toSet()) {
            icon(sender)?.let { icons[sender] = it }
        }
        // Only the newest are kept, as the style itself would.
        val kept = messages.takeLast(NotificationCompat.MessagingStyle.MAXIMUM_RETAINED_MESSAGES)
        return kept.mapIndexed { index, message ->
            val person = message.person ?: return@mapIndexed message
            val first = index == 0 || kept[index - 1].person?.key != person.key
            val runIcon = if (first) person.key?.let(icons::get) else null
            if (runIcon == null && person.icon == null) return@mapIndexed message
            NotificationCompat.MessagingStyle.Message(
                message.text,
                message.timestamp,
                person.toBuilder().setIcon(runIcon).build(),
            ).also { it.extras.putAll(message.extras) }
        }
    }

    /**
     * [silent] posts it without alerting, beside notifications that did.
     * [lost] marks it as standing in for a message no wake can name, so
     * [cancelGeneric] leaves it. Re-posting a marked one keeps the mark.
     */
    fun postGeneric(silent: Boolean = false, lost: Boolean = false) {
        val tap = PendingIntent.getActivity(
            context,
            GENERIC_ID,
            context.packageManager.getLaunchIntentForPackage(context.packageName)
                ?: throw IllegalStateException("No launch intent"),
            PendingIntent.FLAG_UPDATE_CURRENT or PendingIntent.FLAG_IMMUTABLE,
        )
        val notification = NotificationCompat.Builder(context, OTHER_CHANNEL)
            .setSmallIcon(R.drawable.ic_stat_buzz)
            .setContentTitle(context.getString(R.string.app_name))
            .setContentText(context.getString(R.string.notification_new_activity))
            .setCategory(NotificationCompat.CATEGORY_MESSAGE)
            .setAutoCancel(true)
            .setContentIntent(tap)
            .setSilent(silent)
            .addExtras(Bundle().apply { putBoolean(LOST_EXTRA, lost || genericLost()) })
            .build()
        AgeRestriction.unlessRestricted { manager.notify(GENERIC_TAG, GENERIC_ID, notification) }
    }

    /** Leaves a generic notification that stands in for a lost message. */
    fun cancelGeneric() {
        if (!genericLost()) manager.cancel(GENERIC_TAG, GENERIC_ID)
    }

    /**
     * Posts the generic notification marked lost, so later wakes leave it. A
     * card this wake already showed ([shownThisWake]), and the user has since
     * cleared, stays cleared. Returns whether it is showing.
     */
    fun keepGeneric(shownThisWake: Boolean, silent: Boolean): Boolean {
        if (shownThisWake && activeGeneric() == null) return false
        postGeneric(silent, lost = true)
        return true
    }

    private fun genericLost(): Boolean = activeGeneric()?.notification?.extras?.getBoolean(LOST_EXTRA) == true

    private fun activeGeneric() =
        manager.activeNotifications.firstOrNull { it.tag == GENERIC_TAG && it.id == GENERIC_ID }

    private fun existingStyle(tag: String): NotificationCompat.MessagingStyle? =
        manager.activeNotifications
            .firstOrNull { it.tag == tag && it.id == CONVERSATION_ID }
            ?.notification
            ?.let { NotificationCompat.MessagingStyle.extractMessagingStyleFromNotification(it) }
}

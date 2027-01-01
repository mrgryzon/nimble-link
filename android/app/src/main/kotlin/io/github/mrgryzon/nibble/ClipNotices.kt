// SPDX-License-Identifier: GPL-3.0-or-later
package io.github.mrgryzon.nibble

import android.annotation.SuppressLint
import android.app.Activity
import android.app.KeyguardManager
import android.app.Notification
import android.app.NotificationChannel
import android.app.NotificationManager
import android.app.PendingIntent
import android.content.Context
import android.content.Intent
import android.content.res.Resources
import android.graphics.drawable.Icon
import android.net.Uri
import android.os.Build
import android.os.Bundle
import android.os.Handler
import android.os.Looper
import android.os.PowerManager
import android.os.SystemClock
import android.text.format.Formatter
import android.widget.Toast
import io.github.mrgryzon.nibble.core.ffi.ItemId
import io.github.mrgryzon.nibble.core.ffi.WaitingClip

private const val CHANNEL = "waiting"

/** One notification for each device: the tag names it. */
private const val TAG_PREFIX = "clip:"
private const val NOTIFICATION = 3

/** For so long the system may not list yet what was just posted. */
private const val POSTING_MS = 5_000L

/** How long after writing one is looked at again, and how often at most. */
private const val CHECK_MS = 1_200L
private const val CHECKS = 10

/** The text that a notification was written with, to compare. */
private fun Notification.text() = extras.getCharSequence(Notification.EXTRA_TEXT)?.toString()

/** The ID of the item, nothing of its content. */
private const val EXTRA_ITEM = "io.github.mrgryzon.nibble.ITEM"

private const val KEY_PREVIEWS = "clip_previews"

/** The user's "Show the text in notifications", on by default. */
internal fun previewsWanted(context: Context) = preferences(context).getBoolean(KEY_PREVIEWS, true)

@SuppressLint("UseKtx") // As in saveSyncWanted.
internal fun savePreviewsWanted(context: Context, on: Boolean) {
    preferences(context).edit().putBoolean(KEY_PREVIEWS, on).apply()
    NodeRunner.previewsChanged()
}

/** Whether the user has turned off what [ClipNotices] posts. */
internal fun clipNoticesOff(context: Context): Boolean {
    val manager = context.getSystemService(NotificationManager::class.java)
    return !manager.areNotificationsEnabled() ||
        manager.getNotificationChannel(CHANNEL)?.importance == NotificationManager.IMPORTANCE_NONE
}

/** The item's ID and nothing of it: what makes each button's PendingIntent its own. */
private fun clipUri(id: ItemId): Uri = Uri.Builder().scheme("nibble").authority("clip")
    .appendPath(id.origin).appendPath(id.counter.toString()).build()

internal fun clipId(intent: Intent): ItemId? {
    val path = intent.data?.pathSegments ?: return null
    if (path.size != 2) return null
    return ItemId(path[0], path[1].toULongOrNull() ?: return null)
}

internal fun Resources.clipTitle(clip: WaitingClip, device: String): String = getString(
    when {
        clip.sensitive -> R.string.clip_password_from
        clip.image != null -> R.string.clip_picture_from
        else -> R.string.clip_text_from
    },
    device,
)

/** A button named an item that has gone. A newer one of that device stays as it is. */
internal fun clipGone(context: Context, id: ItemId) {
    Toast.makeText(context, R.string.clip_gone, Toast.LENGTH_SHORT).show()
    // Left from a process that has ended.
    if (NodeRunner.waiting.value.none { it.from == id.origin }) {
        context.getSystemService(NotificationManager::class.java)
            .cancel(TAG_PREFIX + id.origin, NOTIFICATION)
    }
}

/**
 * The notifications about copies that wait, each up as long as its item. The text shows only
 * while the phone is unlocked (and never with previews off, or of a password). Main thread only.
 */
@SuppressLint("MissingPermission", "NotificationPermission") // Without it the system drops them.
internal class ClipNotices(private val context: Context) {
    private val manager = context.getSystemService(NotificationManager::class.java)
    private val shown = mutableMapOf<String, WaitingClip>()
    private val posted = mutableMapOf<String, Long>()

    /** What is meant to be on the screen, by device. */
    private val wanted = mutableMapOf<String, Notification>()
    private val handler = Handler(Looper.getMainLooper())
    private var checks = 0
    private val check = Runnable { lookAgain() }

    init {
        manager.createNotificationChannel(
            NotificationChannel(
                CHANNEL,
                context.getString(R.string.channel_waiting),
                NotificationManager.IMPORTANCE_HIGH,
            ),
        )
        // What an ended process left behind: its items are gone.
        manager.activeNotifications.forEach {
            if (it.tag?.startsWith(TAG_PREFIX) == true) manager.cancel(it.tag, it.id)
        }
    }

    /** [list] is all that waits now. */
    fun show(list: List<WaitingClip>, device: (String) -> String) {
        (shown.keys - list.map { it.from }.toSet()).forEach {
            manager.cancel(TAG_PREFIX + it, NOTIFICATION)
            shown -= it
            posted -= it
            wanted -= it
        }
        list.forEach {
            // One that did not change stays as it is, also swiped away.
            if (shown[it.from]?.id == it.id) return@forEach
            shown[it.from] = it
            posted[it.from] = SystemClock.elapsedRealtime()
            write(it, device(it.from))
        }
    }

    /** The lock or the preview setting changed: those still up are written anew. */
    fun refresh(device: (String) -> String) {
        val up = manager.activeNotifications.map { it.tag }.toSet()
        val now = SystemClock.elapsedRealtime()
        // One posted a moment ago may be missing there. Its text must not stay, so better show
        // one again that was swiped away at once.
        shown.values.filter {
            TAG_PREFIX + it.from in up || now - (posted[it.from] ?: 0) < POSTING_MS
        }.forEach { write(it, device(it.from)) }
    }

    fun clear() {
        handler.removeCallbacks(check)
        show(emptyList()) { "" }
    }

    /**
     * Newer Android drops an update without a word when the app has just made a few others. An
     * old text must not stay on the lock screen, nor the buttons of an item that has gone.
     */
    private fun lookAgain() {
        val up = manager.activeNotifications.associate { it.tag to it.notification }
        var wrong = false
        wanted.forEach { (from, notification) ->
            val there = up[TAG_PREFIX + from] ?: return@forEach
            if (there.text() != notification.text() || there.extras.getString(EXTRA_ITEM) != notification.extras.getString(EXTRA_ITEM)
            ) {
                wrong = true
                manager.notify(TAG_PREFIX + from, NOTIFICATION, notification)
            }
        }
        if (wrong && checks++ < CHECKS) handler.postDelayed(check, CHECK_MS)
    }

    private fun locked() =
        context.getSystemService(KeyguardManager::class.java).isKeyguardLocked ||
            !context.getSystemService(PowerManager::class.java).isInteractive

    private fun write(clip: WaitingClip, device: String) {
        val size = Formatter.formatShortFileSize(context, clip.size.toLong())
        val text = noticeText(clip, previewsWanted(context) && !locked()) ?: when {
            clip.sensitive -> context.getString(R.string.clip_password)
            clip.image != null -> context.getString(R.string.clip_picture, size)
            else -> context.getString(R.string.clip_text, size)
        }
        val copy = action(
            R.string.action_copy,
            // A window: before Android 12 it is what makes a locked phone ask to unlock.
            PendingIntent.getActivity(
                context,
                0,
                Intent(context, TakeClipActivity::class.java)
                    .addFlags(Intent.FLAG_ACTIVITY_NEW_TASK)
                    .setData(clipUri(clip.id)),
                PendingIntent.FLAG_IMMUTABLE,
            ),
            unlock = true,
        )
        val discard = action(
            R.string.action_discard,
            PendingIntent.getService(
                context,
                0,
                Intent(context, SyncService::class.java)
                    .setAction(ACTION_DISCARD)
                    .setData(clipUri(clip.id)),
                PendingIntent.FLAG_IMMUTABLE,
            ),
        )
        val open = PendingIntent.getActivity(
            context,
            0,
            Intent(context, MainActivity::class.java).addFlags(Intent.FLAG_ACTIVITY_SINGLE_TOP),
            PendingIntent.FLAG_IMMUTABLE,
        )
        fun builder(title: String) = Notification.Builder(context, CHANNEL)
            .setSmallIcon(R.drawable.ic_sync)
            .setContentTitle(title)
            .setContentIntent(open)
            .setWhen(clip.arrivedUnix.toLong() * 1000)
            .setShowWhen(true)
            // Newer items of one device do not ring again.
            .setOnlyAlertOnce(true)
            .addExtras(Bundle().apply { putString(EXTRA_ITEM, clipUri(clip.id).toString()) })
            .addAction(copy)
            .addAction(discard)
        val notification = builder(context.resources.clipTitle(clip, device))
            .setContentText(text)
            .setStyle(Notification.BigTextStyle().bigText(text))
            .setVisibility(Notification.VISIBILITY_PRIVATE)
            .setPublicVersion(builder(context.getString(R.string.clip_public)).build())
            .build()
        manager.notify(TAG_PREFIX + clip.from, NOTIFICATION, notification)
        wanted[clip.from] = notification
        checks = 0
        // Not put off by a device that sends all the time.
        if (!handler.hasCallbacks(check)) handler.postDelayed(check, CHECK_MS)
    }

    private fun action(title: Int, intent: PendingIntent, unlock: Boolean = false): Notification.Action {
        val action = Notification.Action.Builder(
            Icon.createWithResource(context, R.drawable.ic_sync),
            context.getString(title),
            intent,
        )
        if (unlock && Build.VERSION.SDK_INT >= Build.VERSION_CODES.S) action.setAuthenticationRequired(true)
        return action.build()
    }

    companion object {
        const val ACTION_DISCARD = "io.github.mrgryzon.nibble.CLIP_DISCARD"
    }
}

/** "Copy" of a notification: an invisible window that takes the item and goes. */
class TakeClipActivity : Activity() {
    override fun onCreate(savedInstanceState: Bundle?) {
        super.onCreate(savedInstanceState)
        val id = clipId(intent)
        if (savedInstanceState == null && id != null && !NodeRunner.takeClip(id)) {
            clipGone(applicationContext, id)
        }
        finish()
    }
}

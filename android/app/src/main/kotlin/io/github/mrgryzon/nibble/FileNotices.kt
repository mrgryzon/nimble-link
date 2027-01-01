// SPDX-License-Identifier: GPL-3.0-or-later
package io.github.mrgryzon.nibble

import android.annotation.SuppressLint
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
import android.text.format.Formatter
import io.github.mrgryzon.nibble.core.ffi.FileFailure
import io.github.mrgryzon.nibble.core.ffi.FileTransfer
import java.util.UUID

private const val PROGRESS_CHANNEL = "files"
private const val ASK_CHANNEL = "files_ask"
private const val DONE_CHANNEL = "files_done"

private const val PROGRESS_ID = 2
private const val ASK_TAG = "ask"
private const val DONE_TAG = "done"

/** A name in a notification, which is one line of a narrow screen. */
private const val NAME_CHARS = 40
private const val LINES = 6
private const val SENT_SHOWN_MS = 15_000L

internal val FileFailure.text: Int
    get() = when (this) {
        FileFailure.DECLINED -> R.string.failure_declined
        FileFailure.NOT_ACCEPTED -> R.string.failure_not_accepted
        FileFailure.NO_ANSWER -> R.string.failure_no_answer
        FileFailure.BUSY -> R.string.failure_busy
        FileFailure.INVALID -> R.string.failure_invalid
        FileFailure.CHANGED -> R.string.failure_changed
        FileFailure.UNREADABLE -> R.string.failure_unreadable
        FileFailure.UNAVAILABLE -> R.string.failure_unavailable
        FileFailure.UNREACHABLE -> R.string.failure_unreachable
        FileFailure.CORRUPT -> R.string.failure_corrupt
        FileFailure.NO_SPACE -> R.string.failure_no_space
        FileFailure.FOLDER_MISSING -> R.string.failure_folder_missing
        FileFailure.NO_SAFE_NAME -> R.string.failure_no_safe_name
        FileFailure.STORAGE -> R.string.failure_storage
        FileFailure.CANCELLED -> R.string.failure_cancelled
        FileFailure.CANCELLED_BY_PEER -> R.string.failure_cancelled_by_peer
        FileFailure.PEER_REMOVED -> R.string.failure_peer_removed
    }

/** "a.pdf and 2 more", with the name cut to [max] characters. */
internal fun Resources.fileNames(names: List<String>, max: Int): String {
    val first = shortName(cleanText(names.firstOrNull().orEmpty(), Int.MAX_VALUE), max)
    return if (names.size <= 1) {
        first
    } else {
        getQuantityString(R.plurals.files_and_more, names.size - 1, first, names.size - 1)
    }
}

internal fun Resources.outcomeTitle(o: Outcome, device: String): String {
    val count = o.saved.size
    return when {
        o.incoming && count > 0 ->
            getQuantityString(R.plurals.files_received, count, count, device)
        o.incoming -> getString(R.string.files_not_received, device)
        o.failed.isEmpty() -> getQuantityString(R.plurals.files_sent, count, count, device)
        else -> getString(R.string.files_not_sent, device)
    }
}

/** The stored names, then each file that failed with its reason. */
internal fun Resources.outcomeLines(o: Outcome, max: Int, lines: Int): List<String> {
    fun name(n: String) = shortName(cleanText(n, Int.MAX_VALUE), max)
    // One reason for all of them is said once.
    val reason = o.failed.map { it.second }.distinct().singleOrNull()
    val all = o.saved.map(::name) + if (reason != null && o.saved.isEmpty()) {
        listOf(getString(reason.text))
    } else {
        o.failed.map { (n, why) -> getString(R.string.file_failed, name(n), getString(why.text)) }
    }
    return if (all.size <= lines) {
        all
    } else {
        all.take(lines - 1) + getString(R.string.files_more_lines, all.size - lines + 1)
    }
}

/**
 * The notifications about files. They name files, so on a locked screen they show without the
 * names. Everything here runs on the main thread.
 */
@SuppressLint("MissingPermission", "NotificationPermission") // Without it the system drops them.
internal class FileNotices(private val context: Context) {
    private val manager = context.getSystemService(NotificationManager::class.java)
    private val resources get() = context.resources
    private val asked = mutableSetOf<ULong>()

    init {
        listOf(
            Triple(PROGRESS_CHANNEL, R.string.channel_files, NotificationManager.IMPORTANCE_LOW),
            Triple(ASK_CHANNEL, R.string.channel_files_ask, NotificationManager.IMPORTANCE_HIGH),
            Triple(DONE_CHANNEL, R.string.channel_files_done, NotificationManager.IMPORTANCE_DEFAULT),
        ).forEach { (id, name, importance) ->
            manager.createNotificationChannel(
                NotificationChannel(id, context.getString(name), importance),
            )
        }
    }

    private fun builder(channel: String, title: String) = Notification.Builder(context, channel)
        .setSmallIcon(R.drawable.ic_sync)
        .setContentTitle(title)
        .setVisibility(Notification.VISIBILITY_PRIVATE)
        .setPublicVersion(
            Notification.Builder(context, channel)
                .setSmallIcon(R.drawable.ic_sync)
                .setContentTitle(context.getString(R.string.files_public))
                .build(),
        )
        .setContentIntent(
            PendingIntent.getActivity(
                context,
                0,
                Intent(context, MainActivity::class.java).addFlags(Intent.FLAG_ACTIVITY_SINGLE_TOP),
                PendingIntent.FLAG_IMMUTABLE,
            ),
        )

    private fun action(title: Int, intent: PendingIntent, locked: Boolean = false): Notification.Action {
        val action = Notification.Action.Builder(
            Icon.createWithResource(context, R.drawable.ic_sync),
            context.getString(title),
            intent,
        )
        if (locked && Build.VERSION.SDK_INT >= Build.VERSION_CODES.S) {
            action.setAuthenticationRequired(true)
        }
        return action.build()
    }

    /** IDs start again with each process: [nonce] keeps an old button from answering a new one. */
    private fun service(action: String, id: ULong) = PendingIntent.getService(
        context,
        0,
        Intent(context, SyncService::class.java)
            .setAction(action)
            .setData(Uri.parse("nibble:$action/$nonce/$id"))
            .putExtra(EXTRA_TRANSFER, id.toLong())
            .putExtra(EXTRA_NONCE, nonce),
        PendingIntent.FLAG_IMMUTABLE,
    )

    fun ask(t: FileTransfer, device: String) {
        asked += t.id
        val text = context.getString(
            R.string.files_ask_text,
            resources.fileNames(t.names, NAME_CHARS),
            Formatter.formatShortFileSize(context, t.totalBytes.toLong()),
        )
        val notification = builder(ASK_CHANNEL, context.getString(R.string.files_ask_title, device))
            .setContentText(text)
            .setStyle(Notification.BigTextStyle().bigText(text))
            .addAction(action(R.string.action_accept, service(ACTION_ACCEPT, t.id), locked = true))
            .addAction(action(R.string.action_decline, service(ACTION_DECLINE, t.id)))
            .build()
        manager.notify(ASK_TAG, t.id.toInt(), notification)
    }

    /** Takes away the questions that are not asked any more. */
    fun stillAsked(ids: Set<ULong>) {
        asked.filter { it !in ids }.forEach {
            manager.cancel(ASK_TAG, it.toInt())
            asked -= it
        }
    }

    /** One notification for all that runs; [running] is empty when nothing does. */
    fun progress(running: List<FileTransfer>, device: (String) -> String) {
        val one = running.singleOrNull()
        if (running.isEmpty()) {
            manager.cancel(PROGRESS_ID)
            return
        }
        val done = running.sumOf { it.doneBytes }
        val total = running.sumOf { it.totalBytes }
        val title = when {
            one == null -> resources.getQuantityString(
                R.plurals.files_transfers,
                running.size,
                running.size,
            )
            one.incoming -> context.getString(R.string.files_receiving_from, device(one.peer))
            else -> context.getString(R.string.files_sending_to, device(one.peer))
        }
        val builder = builder(PROGRESS_CHANNEL, title)
            .setProgress(1000, (progress(done, total) * 1000).toInt(), false)
            .setOnlyAlertOnce(true)
            .setOngoing(true)
        if (one != null) {
            builder.setContentText(resources.fileNames(one.names, NAME_CHARS))
                .addAction(action(R.string.action_cancel, service(ACTION_CANCEL, one.id)))
        }
        manager.notify(PROGRESS_ID, builder.build())
    }

    fun ended(o: Outcome, device: String) {
        if (o.cancelledHere) return
        val quiet = !o.incoming && o.failed.isEmpty()
        val title = resources.outcomeTitle(o, device)
        val lines = resources.outcomeLines(o, NAME_CHARS, LINES).joinToString("\n")
        val builder = builder(if (quiet) PROGRESS_CHANNEL else DONE_CHANNEL, title)
            .setContentText(lines.substringBefore('\n'))
            .setStyle(Notification.BigTextStyle().bigText(lines))
            .setAutoCancel(true)
        if (quiet) builder.setTimeoutAfter(SENT_SHOWN_MS)
        val folder = o.folder
        if (o.incoming && o.saved.isNotEmpty() && folder != null) {
            val open = PendingIntent.getActivity(
                context,
                0,
                openFolderIntent(folder),
                PendingIntent.FLAG_IMMUTABLE,
            )
            builder.addAction(action(R.string.action_open_folder, open, locked = true))
        }
        manager.notify(DONE_TAG, o.id.toInt(), builder.build())
    }

    /** The node is gone, and with it what questions and progress were about. */
    fun clear() {
        stillAsked(emptySet())
        manager.cancel(PROGRESS_ID)
    }

    companion object {
        private val nonce = UUID.randomUUID().toString()

        const val ACTION_ACCEPT = "io.github.mrgryzon.nibble.FILES_ACCEPT"
        const val ACTION_DECLINE = "io.github.mrgryzon.nibble.FILES_DECLINE"
        const val ACTION_CANCEL = "io.github.mrgryzon.nibble.FILES_CANCEL"
        private const val EXTRA_TRANSFER = "transfer"
        private const val EXTRA_NONCE = "nonce"

        /** The transfer that a button of ours, of this process, is about. */
        fun transfer(intent: Intent): ULong? = intent
            .takeIf { it.getStringExtra(EXTRA_NONCE) == nonce }
            ?.getLongExtra(EXTRA_TRANSFER, 0)
            ?.takeIf { it > 0 }
            ?.toULong()
    }
}

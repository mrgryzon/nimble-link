// SPDX-License-Identifier: GPL-3.0-or-later
package io.github.mrgryzon.nibble

import io.github.mrgryzon.nibble.core.ffi.FailedFile
import io.github.mrgryzon.nibble.core.ffi.FileFailure
import io.github.mrgryzon.nibble.core.ffi.FilePhase
import io.github.mrgryzon.nibble.core.ffi.FileTransfer

/*
 * What is said about transfers, without Android, so that the JVM tests cover it.
 */

/** What an unfinished transfer is doing, as shown. */
internal enum class Doing { ASKING_HERE, WAITING_DEVICE, WAITING_ANSWER, WAITING, SENDING, RECEIVING }

/** [connected]: the other device is, now. The core does not say when a connection is lost. */
internal fun doing(transfer: FileTransfer, connected: Boolean): Doing = when {
    transfer.phase == FilePhase.Asking -> Doing.ASKING_HERE
    !connected -> Doing.WAITING_DEVICE
    transfer.phase == FilePhase.Running ->
        if (transfer.incoming) Doing.RECEIVING else Doing.SENDING
    // Between two files of an accepted offer.
    !transfer.incoming && transfer.doneBytes > 0u -> Doing.SENDING
    !transfer.incoming -> Doing.WAITING_ANSWER
    else -> Doing.WAITING
}

/** Between 0 and 1. */
internal fun progress(done: ULong, total: ULong): Float =
    if (total == 0uL) 0f else (done.toDouble() / total.toDouble()).toFloat().coerceIn(0f, 1f)

/** A transfer that is over. [files]: how many were offered. */
internal data class Outcome(
    val id: ULong,
    val peer: String,
    val incoming: Boolean,
    val folder: String?,
    val files: Int,
    /** The names of the stored files (incoming), or of those that arrived. */
    val saved: List<String>,
    /** The offered name and the reason of each file that was not. */
    val failed: List<Pair<String, FileFailure>>,
) {
    /** The user cancelled here: nothing to tell them. */
    val cancelledHere: Boolean
        get() = failed.isNotEmpty() && failed.all { it.second == FileFailure.CANCELLED }

    companion object {
        /** Null for a transfer that is not over. */
        fun of(t: FileTransfer): Outcome? {
            val ended = t.phase as? FilePhase.Ended ?: return null
            fun name(f: FailedFile) = t.names.getOrElse(f.index.toInt()) { "" }
            return Outcome(
                t.id,
                t.peer,
                t.incoming,
                t.folder,
                t.names.size,
                ended.saved,
                ended.failed.map { name(it) to it.reason },
            )
        }
    }
}

/**
 * May the notification's "Accept" be taken? From Android 12 on the system asks for the unlock
 * itself; before, its button works on a locked phone.
 */
internal fun mayAccept(sdk: Int, locked: Boolean) = sdk >= 31 || !locked

/** What has to have arrived or left for the processor to be kept awake once more. */
internal const val AWAKE_BYTES = 1L shl 20

/** A transfer that begins after a pause wakes without bytes, but only this often. */
internal const val AWAKE_START_MS = 10 * 60_000L

internal enum class Awake { RENEW, LEAVE, RELEASE }

/**
 * When to renew the wake lock of the transfers. Any progress was enough once, so a device that
 * sends a byte now and then kept the phone awake; ending and starting again would do the same.
 */
internal class AwakeRule {
    private var seen = emptyMap<ULong, ULong>()
    private var moved = 0L
    private var started: Long? = null

    /** [running] is the bytes done of each transfer that moves now, [now] in milliseconds. */
    fun step(running: Map<ULong, ULong>, now: Long): Awake {
        val idle = seen.isEmpty()
        running.forEach { (id, done) ->
            // What was there when a transfer first showed up did not arrive just now.
            val before = seen[id] ?: done
            if (done > before) moved += (done - before).toLong()
        }
        seen = running.toMap()
        if (running.isEmpty()) return Awake.RELEASE
        val start = idle && started.let { it == null || now - it >= AWAKE_START_MS }
        if (start) started = now
        if (!start && moved < AWAKE_BYTES) return Awake.LEAVE
        moved = 0
        return Awake.RENEW
    }
}

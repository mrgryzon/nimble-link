// SPDX-License-Identifier: GPL-3.0-or-later
package io.github.mrgryzon.nibble

import android.content.Context
import android.widget.Toast
import io.github.mrgryzon.nibble.core.ffi.SkipReason
import kotlinx.coroutines.MainScope

/**
 * Sends run here, not in the window that asked: what the user shared is still sent if the
 * window is closed while the node starts. [NodeRunner.send] limits how long that takes.
 */
internal val sends = MainScope()

/** What became of something the user wanted to send. */
internal sealed interface SendResult {
    /** To this many connected devices. */
    data class Sent(val devices: Int, val image: Boolean = false) : SendResult

    /** No device is connected: the core offers it to those that connect within 10 minutes. */
    data object Kept : SendResult

    /** Silent here ("Where to sync"). [kept]: it goes out at the next connection. */
    data class Silent(val kept: Boolean) : SendResult

    /** Sensitive, and no device to get it is connected: it is never kept (05 §5.8). */
    data object NoneConnected : SendResult

    data object SyncOff : SendResult

    /** No Wi-Fi, or the node cannot start. */
    data object NotRunning : SendResult

    data object NoDevice : SendResult

    data object ImageTooLarge : SendResult

    data object ImageUnreadable : SendResult

    data class Skipped(val reason: SkipReason) : SendResult
}

/** For an item the core has created and offers to [devices] connected ones. */
internal fun delivery(devices: Int, sensitive: Boolean, image: Boolean, silent: Boolean): SendResult =
    when {
        devices > 0 -> SendResult.Sent(devices, image)
        silent -> SendResult.Silent(kept = !sensitive)
        sensitive -> SendResult.NoneConnected
        else -> SendResult.Kept
    }

private fun SendResult.text(context: Context): String = when (this) {
    is SendResult.Sent -> context.resources.getQuantityString(
        if (image) R.plurals.send_image_sent else R.plurals.send_sent,
        devices,
        devices,
    )
    SendResult.Kept -> context.getString(R.string.send_kept)
    is SendResult.Silent ->
        context.getString(if (kept) R.string.send_silent else R.string.send_silent_not_kept)
    SendResult.NoneConnected -> context.getString(R.string.send_none_connected)
    SendResult.SyncOff -> context.getString(R.string.send_sync_off)
    SendResult.NotRunning -> context.getString(R.string.send_not_running)
    SendResult.NoDevice -> context.getString(R.string.send_no_device)
    SendResult.ImageTooLarge -> context.getString(R.string.send_image_too_large)
    SendResult.ImageUnreadable -> context.getString(R.string.send_image_unreadable)
    is SendResult.Skipped -> context.getString(
        when (reason) {
            SkipReason.Empty, SkipReason.NotText -> R.string.send_empty
            SkipReason.OwnWrite, SkipReason.Echo -> R.string.send_received
            SkipReason.Excluded -> R.string.send_excluded
            SkipReason.PairingUri -> R.string.send_pairing_link
            SkipReason.Sensitive -> R.string.send_sensitive
            is SkipReason.TooLarge -> R.string.send_too_large
            SkipReason.NotRunning -> R.string.send_not_running
            SkipReason.NotAnImage -> R.string.send_image_unreadable
            SkipReason.ImagesOff, SkipReason.CounterExhausted -> R.string.send_failed
        },
    )
}

internal fun SendResult.show(context: Context) =
    Toast.makeText(context, text(context), Toast.LENGTH_SHORT).show()

private fun FilesSent.text(context: Context): String = when (this) {
    is FilesSent.Started -> context.getString(R.string.files_sending_to, device)
    is FilesSent.Waiting -> context.getString(R.string.files_waiting_for, device)
    FilesSent.SyncOff -> context.getString(R.string.send_sync_off)
    FilesSent.NotRunning -> context.getString(R.string.send_not_running)
    FilesSent.NoDevice -> context.getString(R.string.send_no_device)
    FilesSent.TooMany -> context.getString(R.string.files_too_many)
    FilesSent.Unreadable -> context.getString(R.string.files_unreadable)
}

internal fun FilesSent.show(context: Context) =
    Toast.makeText(context, text(context), Toast.LENGTH_LONG).show()

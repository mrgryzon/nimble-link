// SPDX-License-Identifier: GPL-3.0-or-later
package io.github.mrgryzon.nibble

import android.content.res.Resources

internal fun SyncState.text(resources: Resources): String = when (this) {
    SyncState.Stopped -> resources.getString(R.string.state_stopped)
    SyncState.Starting -> resources.getString(R.string.state_starting)
    SyncState.NoWifi -> resources.getString(R.string.state_no_wifi)
    is SyncState.Running -> if (blocked) {
        resources.getString(R.string.state_blocked)
    } else {
        resources.getQuantityString(R.plurals.state_running, connected, connected)
    }
    is SyncState.Silent -> resources.getString(
        if (blocked) R.string.state_blocked else why.text,
    )
    is SyncState.Failed -> resources.getString(
        when (reason) {
            Failure.IDENTITY -> R.string.failed_identity
            Failure.IN_USE -> R.string.failed_in_use
            Failure.NETWORK -> R.string.failed_network
            Failure.OTHER -> R.string.failed_other
        },
    )
}

internal val Silence.text: Int
    get() = when (this) {
        Silence.WAITING -> R.string.silent_waiting
        Silence.NOT_CHOSEN -> R.string.silent_not_chosen
        Silence.NO_PERMISSION -> R.string.silent_no_permission
        Silence.LOCATION_OFF -> R.string.silent_location_off
    }

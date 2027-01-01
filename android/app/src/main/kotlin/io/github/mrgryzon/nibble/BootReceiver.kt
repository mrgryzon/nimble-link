// SPDX-License-Identifier: GPL-3.0-or-later
package io.github.mrgryzon.nibble

import android.content.BroadcastReceiver
import android.content.Context
import android.content.Intent

/**
 * Starts sync after a boot and after an update. Android sends neither to an app that was
 * installed but never opened.
 */
class BootReceiver : BroadcastReceiver() {
    override fun onReceive(context: Context, intent: Intent) {
        val ours = intent.action == Intent.ACTION_BOOT_COMPLETED ||
            intent.action == Intent.ACTION_MY_PACKAGE_REPLACED
        if (ours && syncWanted(context)) SyncService.start(context)
    }
}

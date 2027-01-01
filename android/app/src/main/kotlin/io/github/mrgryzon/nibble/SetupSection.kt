// SPDX-License-Identifier: GPL-3.0-or-later
package io.github.mrgryzon.nibble

import android.Manifest
import android.annotation.SuppressLint
import android.os.Build
import androidx.activity.compose.LocalActivity
import androidx.activity.compose.rememberLauncherForActivityResult
import androidx.activity.result.contract.ActivityResultContracts
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.FlowRow
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.padding
import androidx.compose.material3.Button
import androidx.compose.material3.Text
import androidx.compose.runtime.Composable
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.saveable.rememberSaveable
import androidx.compose.runtime.setValue
import androidx.compose.ui.Modifier
import androidx.compose.ui.res.stringResource
import androidx.compose.ui.unit.dp

/**
 * Asks for one permission. After a refusal that Android no longer asks about, the app's settings
 * open. [onResult] runs after every answer.
 */
@Composable
internal fun rememberPermissionRequest(onResult: (Boolean) -> Unit): (String) -> Unit {
    val activity = checkNotNull(LocalActivity.current)
    var asked by rememberSaveable { mutableStateOf("") }
    var rationaleBefore by rememberSaveable { mutableStateOf(false) }
    val launcher = rememberLauncherForActivityResult(ActivityResultContracts.RequestPermission()) {
        // No rationale before and after a refusal: Android did not show its dialog any more.
        if (!it && !rationaleBefore && !activity.shouldShowRequestPermissionRationale(asked)) {
            openAppSettings(activity)
        }
        onResult(it)
    }
    return { permission ->
        asked = permission
        rationaleBefore = activity.shouldShowRequestPermissionRationale(permission)
        launcher.launch(permission)
    }
}

/** The entries for what is missing, or nothing. [onChange] re-reads the list. */
@SuppressLint("InlinedApi") // Each permission is only asked for where [setupItems] lists it.
@Composable
internal fun SetupSection(items: List<SetupItem>, onChange: () -> Unit) {
    val activity = checkNotNull(LocalActivity.current)
    val ask = rememberPermissionRequest {
        // Updates the state line and posts the notification.
        if (syncWanted(activity)) SyncService.start(activity)
        onChange()
    }
    fun dismissed(item: SetupItem) {
        dismiss(activity, item)
        onChange()
    }

    if (items.isEmpty()) return
    Heading(R.string.setup)
    Group {
        items.forEachIndexed { index, item ->
            if (index > 0) Divide()
            when (item) {
                SetupItem.LOCAL_NETWORK -> SetupEntry(
                    R.string.setup_local_network,
                    R.string.setup_local_network_why,
                    R.string.action_allow,
                    { ask(Manifest.permission.ACCESS_LOCAL_NETWORK) },
                )
                SetupItem.NOTIFICATIONS -> SetupEntry(
                    R.string.setup_notifications,
                    R.string.setup_notifications_why,
                    R.string.action_allow,
                    { ask(Manifest.permission.POST_NOTIFICATIONS) },
                )
                SetupItem.BATTERY -> SetupEntry(
                    R.string.setup_battery,
                    R.string.setup_battery_why,
                    R.string.action_allow,
                    { requestBatteryExemption(activity) },
                    R.string.action_not_now to { dismissed(item) },
                )
                SetupItem.AUTOSTART -> SetupEntry(
                    R.string.setup_autostart,
                    R.string.setup_autostart_why,
                    R.string.action_open_settings,
                    { openAutostart(activity) },
                    R.string.action_done to { dismissed(item) },
                )
                SetupItem.TILE -> SetupEntry(
                    R.string.setup_tile,
                    R.string.setup_tile_why,
                    R.string.action_add,
                    {
                        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.TIRAMISU) {
                            requestTile(activity) { dismissed(item) }
                        }
                    },
                    R.string.action_not_now to { dismissed(item) },
                )
            }
        }
    }
}

@Composable
private fun SetupEntry(
    title: Int,
    why: Int,
    button: Int,
    onClick: () -> Unit,
    dismiss: Pair<Int, () -> Unit>? = null,
) {
    Column(Modifier.fillMaxWidth().padding(horizontal = 14.dp, vertical = 12.dp)) {
        Title(stringResource(title))
        Sub(stringResource(why))
        // Under each other where a large font leaves no room beside.
        FlowRow(Modifier.padding(top = 4.dp), horizontalArrangement = Arrangement.spacedBy(8.dp)) {
            Button(onClick) { Text(stringResource(button)) }
            dismiss?.let { (label, onDismiss) -> TextAction(stringResource(label), onDismiss) }
        }
    }
}

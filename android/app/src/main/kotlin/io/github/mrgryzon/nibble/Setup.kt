// SPDX-License-Identifier: GPL-3.0-or-later
package io.github.mrgryzon.nibble

import android.Manifest
import android.annotation.SuppressLint
import android.app.StatusBarManager
import android.content.ActivityNotFoundException
import android.content.ComponentName
import android.content.Context
import android.content.Intent
import android.content.pm.PackageManager
import android.graphics.drawable.Icon
import android.net.Uri
import android.os.Build
import android.os.PowerManager
import android.provider.Settings
import androidx.annotation.RequiresApi

private const val KEY_DISMISSED = "setup_dismissed"
private const val LOCAL_NETWORK_SDK = 37

/** Something the user still has to allow, in the order shown. */
internal enum class SetupItem { LOCAL_NETWORK, NOTIFICATIONS, BATTERY, AUTOSTART, TILE }

/** Only what the app can do without, or cannot check, is ever in [dismissed]. */
internal fun setupItems(
    sdk: Int,
    localNetworkGranted: Boolean,
    notificationsGranted: Boolean,
    batteryExempt: Boolean,
    manufacturer: String,
    dismissed: Set<SetupItem>,
): List<SetupItem> = listOfNotNull(
    SetupItem.LOCAL_NETWORK.takeIf { sdk >= LOCAL_NETWORK_SDK && !localNetworkGranted },
    SetupItem.NOTIFICATIONS.takeIf { sdk >= Build.VERSION_CODES.TIRAMISU && !notificationsGranted },
    SetupItem.BATTERY.takeIf { !batteryExempt && it !in dismissed },
    // An app cannot read MIUI's autostart switch.
    SetupItem.AUTOSTART.takeIf { manufacturer.equals("Xiaomi", ignoreCase = true) && it !in dismissed },
    // Before API 33 an app cannot ask; also dismissed once the tile is there.
    SetupItem.TILE.takeIf { sdk >= Build.VERSION_CODES.TIRAMISU && it !in dismissed },
)

private fun granted(context: Context, permission: String) =
    context.checkSelfPermission(permission) == PackageManager.PERMISSION_GRANTED

/** From API 37 the system drops all local network traffic without the permission. */
@SuppressLint("InlinedApi") // Only checked from API 37.
internal fun localNetworkBlocked(context: Context) = Build.VERSION.SDK_INT >= LOCAL_NETWORK_SDK &&
    !granted(context, Manifest.permission.ACCESS_LOCAL_NETWORK)

@SuppressLint("InlinedApi") // [setupItems] ignores what an older system says.
internal fun missingSetup(context: Context): List<SetupItem> {
    val dismissed = dismissed(context)
    return setupItems(
        sdk = Build.VERSION.SDK_INT,
        localNetworkGranted = !localNetworkBlocked(context),
        notificationsGranted = granted(context, Manifest.permission.POST_NOTIFICATIONS),
        batteryExempt = context.getSystemService(PowerManager::class.java)
            .isIgnoringBatteryOptimizations(context.packageName),
        manufacturer = Build.MANUFACTURER,
        dismissed = SetupItem.entries.filter { it.name in dismissed }.toSet(),
    )
}

private fun dismissed(context: Context): Set<String> =
    preferences(context).getStringSet(KEY_DISMISSED, null).orEmpty()

@SuppressLint("UseKtx") // As in saveSyncWanted.
internal fun dismiss(context: Context, item: SetupItem) =
    preferences(context).edit().putStringSet(KEY_DISMISSED, dismissed(context) + item.name).apply()

/** False if there is no such page, or it is not for us. */
private fun open(context: Context, intent: Intent): Boolean = try {
    context.startActivity(intent)
    true
} catch (_: ActivityNotFoundException) {
    false
} catch (_: SecurityException) {
    false
}

private fun packageUri(context: Context) = Uri.fromParts("package", context.packageName, null)

/** The app's page in the system settings. */
internal fun openAppSettings(context: Context) {
    open(context, Intent(Settings.ACTION_APPLICATION_DETAILS_SETTINGS, packageUri(context)))
}

/** The system's dialog that exempts the app from battery optimisation. */
@SuppressLint("BatteryLife") // Only Google Play restricts it, and this app is not for Play.
internal fun requestBatteryExemption(context: Context) {
    val intent = Intent(Settings.ACTION_REQUEST_IGNORE_BATTERY_OPTIMIZATIONS, packageUri(context))
    if (!open(context, intent)) openAppSettings(context)
}

/** The system's dialog that adds our tile; [onAdded] if it is there afterwards. */
@RequiresApi(Build.VERSION_CODES.TIRAMISU)
internal fun requestTile(context: Context, onAdded: () -> Unit) {
    context.getSystemService(StatusBarManager::class.java).requestAddTileService(
        ComponentName(context, SendTileService::class.java),
        context.getString(R.string.action_send_clipboard),
        Icon.createWithResource(context, R.drawable.ic_sync),
        context.mainExecutor,
    ) { result ->
        if (result == StatusBarManager.TILE_ADD_REQUEST_RESULT_TILE_ADDED ||
            result == StatusBarManager.TILE_ADD_REQUEST_RESULT_TILE_ALREADY_ADDED
        ) {
            onAdded()
        }
    }
}

/** MIUI's list of autostart switches, or else the app's settings page. */
internal fun openAutostart(context: Context) {
    val miui = ComponentName(
        "com.miui.securitycenter",
        "com.miui.permcenter.autostart.AutoStartManagementActivity",
    )
    if (!open(context, Intent().setComponent(miui))) openAppSettings(context)
}

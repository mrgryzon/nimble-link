// SPDX-License-Identifier: GPL-3.0-or-later
package io.github.mrgryzon.nibble

import android.Manifest
import android.annotation.SuppressLint
import android.content.Context
import android.content.pm.PackageManager
import android.location.LocationManager
import io.github.mrgryzon.nibble.core.ffi.ListenPolicy

// The setting "Where to sync" (docs/protocol/03 §3.4a).

internal enum class Where { EVERY, FOUND, CHOSEN }

/** Whether the Wi-Fi name can be read, also in the background. */
internal enum class LocationAccess { OK, NO_PERMISSION, OFF }

/** Why the phone is silent. */
enum class Silence { WAITING, NOT_CHOSEN, NO_PERMISSION, LOCATION_OFF }

/** What the node is told, and what to say while it is silent. */
internal data class Rule(val policy: ListenPolicy, val silence: Silence? = null)

/**
 * [name] is the current Wi-Fi's as [wifiName] gives it, [chosen] the list. Both and [access]
 * only matter with [Where.CHOSEN], which never falls back to every network.
 */
internal fun rule(
    where: Where,
    access: LocationAccess,
    name: String?,
    chosen: Set<String>,
): Rule = when (where) {
    Where.EVERY -> Rule(ListenPolicy.OPEN)
    Where.FOUND -> Rule(ListenPolicy.OPEN_WHEN_SEEN, Silence.WAITING)
    Where.CHOSEN -> when {
        access == LocationAccess.NO_PERMISSION -> Rule(ListenPolicy.SILENT, Silence.NO_PERMISSION)
        access == LocationAccess.OFF -> Rule(ListenPolicy.SILENT, Silence.LOCATION_OFF)
        name != null && name in chosen -> Rule(ListenPolicy.OPEN)
        else -> Rule(ListenPolicy.SILENT, Silence.NOT_CHOSEN)
    }
}

/**
 * An SSID as Android gives it (in quotes, or hex digits), or null if it was not told. It is kept
 * and compared in this form and never logged.
 */
internal fun wifiName(ssid: String?): String? =
    // WifiManager.UNKNOWN_SSID, and what a hidden or missing name looks like.
    ssid?.takeUnless { it.isEmpty() || it == "<unknown ssid>" || it == "\"\"" || it == "0x" }

private const val MAX_SHOWN_CHARS = 64

/** A name for the screen: it comes from whoever set up the network. */
internal fun shownWifiName(name: String): String =
    cleanText(name.removeSurrounding("\""), MAX_SHOWN_CHARS)

private const val KEY_WHERE = "where"
private const val KEY_NETWORKS = "where_networks"

internal fun whereToSync(context: Context): Where {
    val saved = preferences(context).getString(KEY_WHERE, null)
    return Where.entries.find { it.name == saved } ?: Where.EVERY
}

@SuppressLint("UseKtx") // As in saveSyncWanted.
internal fun saveWhereToSync(context: Context, where: Where) {
    preferences(context).edit().putString(KEY_WHERE, where.name).apply()
    NodeRunner.whereChanged()
}

internal fun chosenNetworks(context: Context): Set<String> =
    preferences(context).getStringSet(KEY_NETWORKS, null).orEmpty().toSet()

@SuppressLint("UseKtx")
internal fun saveChosenNetworks(context: Context, names: Set<String>) {
    preferences(context).edit().putStringSet(KEY_NETWORKS, names).apply()
    NodeRunner.whereChanged()
}

private fun granted(context: Context, permission: String) =
    context.checkSelfPermission(permission) == PackageManager.PERMISSION_GRANTED

internal fun preciseLocationGranted(context: Context) =
    granted(context, Manifest.permission.ACCESS_FINE_LOCATION)

/** "Allow all the time": the service reads the name while no window of the app is open. */
internal fun backgroundLocationGranted(context: Context) =
    granted(context, Manifest.permission.ACCESS_BACKGROUND_LOCATION)

internal fun locationAccess(context: Context): LocationAccess = when {
    !preciseLocationGranted(context) || !backgroundLocationGranted(context) ->
        LocationAccess.NO_PERMISSION
    !context.getSystemService(LocationManager::class.java).isLocationEnabled -> LocationAccess.OFF
    else -> LocationAccess.OK
}

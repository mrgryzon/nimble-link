// SPDX-License-Identifier: GPL-3.0-or-later
package io.github.mrgryzon.nibble

import android.annotation.SuppressLint
import android.content.Context
import android.net.ConnectivityManager
import android.net.Network
import android.net.NetworkCapabilities
import android.net.NetworkRequest
import android.net.wifi.WifiInfo
import android.net.wifi.WifiManager
import android.os.Build
import android.os.Handler
import android.os.Looper
import androidx.annotation.RequiresApi

/**
 * The names of the Wi-Fi networks, for "Chosen networks" only. Watch only while location access
 * is there: a callback is told what the app may see when it is delivered, and nothing is
 * delivered again when that changes. Main thread.
 */
internal class WifiNames(context: Context, private val onChange: () -> Unit) {
    private val connectivity = context.getSystemService(ConnectivityManager::class.java)
    private val wifi = context.getSystemService(WifiManager::class.java)
    private val names = mutableMapOf<Network, String?>()
    private var watching = false

    /** From API 31 the name comes only to a callback that asks for it. */
    private var callback: ConnectivityManager.NetworkCallback? = null

    fun watch(on: Boolean) {
        if (on == watching) return
        watching = on
        if (Build.VERSION.SDK_INT < Build.VERSION_CODES.S) return
        if (on) {
            register()
        } else {
            callback?.let(connectivity::unregisterNetworkCallback)
            callback = null
            names.clear()
        }
    }

    /** The name of [network] as [wifiName] gives it; null if it cannot be read. */
    fun name(network: Network): String? = when {
        !watching -> null
        Build.VERSION.SDK_INT >= Build.VERSION_CODES.S -> names[network]
        else -> connected()
    }

    /** Android 11 has no other way, and there is one Wi-Fi. */
    @Suppress("DEPRECATION")
    @SuppressLint("MissingPermission") // ACCESS_WIFI_STATE, declared up to API 30.
    private fun connected(): String? = wifiName(wifi.connectionInfo?.ssid)

    @RequiresApi(Build.VERSION_CODES.S)
    private fun register() {
        val new = object : ConnectivityManager.NetworkCallback(FLAG_INCLUDE_LOCATION_INFO) {
            override fun onCapabilitiesChanged(network: Network, capabilities: NetworkCapabilities) {
                val name = wifiName((capabilities.transportInfo as? WifiInfo)?.ssid)
                // Also called for every change of the signal.
                if (network in names && names[network] == name) return
                names[network] = name
                onChange()
            }

            override fun onLost(network: Network) {
                names.remove(network)
                onChange()
            }
        }
        val request = NetworkRequest.Builder()
            .addTransportType(NetworkCapabilities.TRANSPORT_WIFI)
            .addCapability(NetworkCapabilities.NET_CAPABILITY_NOT_VPN)
            .build()
        connectivity.registerNetworkCallback(request, new, Handler(Looper.getMainLooper()))
        callback = new
    }
}

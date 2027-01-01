// SPDX-License-Identifier: GPL-3.0-or-later
package io.github.mrgryzon.nibble

import android.content.Context
import android.net.ConnectivityManager
import android.net.LinkProperties
import android.net.Network
import android.net.NetworkCapabilities
import android.net.NetworkRequest
import android.os.Handler
import android.os.Looper
import android.os.ParcelFileDescriptor
import io.github.mrgryzon.nibble.core.NoHooks
import io.github.mrgryzon.nibble.core.ffi.LocalInterface
import io.github.mrgryzon.nibble.core.ffi.PlatformHooks
import java.io.IOException
import java.net.Inet4Address
import java.net.Inet6Address
import java.net.InetAddress

/** Where the node listens: [address] of the Wi-Fi [network]. */
internal data class WifiTarget(val network: Network, val address: String)

/**
 * The address to listen on: the first IPv4 address that is not link-local, else a unique local
 * or global IPv6 one. [current] stays while it is among the best ones, so that a reordered list
 * (IPv6 temporary addresses) does not move the socket.
 */
internal fun bindAddress(addresses: List<InetAddress>, current: String? = null): String? {
    fun usable(a: InetAddress) =
        !a.isAnyLocalAddress && !a.isLoopbackAddress && !a.isLinkLocalAddress && !a.isMulticastAddress
    val best = addresses.filter { it is Inet4Address && usable(it) }
        .ifEmpty { addresses.filter { it is Inet6Address && usable(it) } }
        // Without the "%wlan0" of a scoped address, which the core cannot parse.
        .map { it.hostAddress.orEmpty().substringBefore('%') }
    return current?.takeIf { it in best } ?: best.firstOrNull()
}

/**
 * The network side of the service's hooks: one Wi-Fi network (not a VPN) is current, only its
 * addresses count as local, and the node's socket is bound to it. Mobile data does neither.
 */
internal class WifiInterfaces(context: Context) : PlatformHooks by NoHooks {
    private val connectivity = context.getSystemService(ConnectivityManager::class.java)
    private val links = mutableMapOf<Network, LinkProperties>()

    // The core reads both from its own threads.
    @Volatile
    private var addresses = emptyList<LocalInterface>()

    @Volatile
    private var network: Network? = null

    /** Null without Wi-Fi or without a usable address. Main thread. */
    var target: WifiTarget? = null
        private set

    /** Called on the main thread when [target] or [localInterfaces] changes. */
    var onChange: (() -> Unit)? = null

    private val callback = object : ConnectivityManager.NetworkCallback() {
        override fun onLinkPropertiesChanged(network: Network, linkProperties: LinkProperties) {
            links[network] = linkProperties
            update()
        }

        override fun onLost(network: Network) {
            links.remove(network)
            update()
        }
    }

    fun register() {
        val request = NetworkRequest.Builder()
            .addTransportType(NetworkCapabilities.TRANSPORT_WIFI)
            .addCapability(NetworkCapabilities.NET_CAPABILITY_NOT_VPN)
            .build()
        connectivity.registerNetworkCallback(request, callback, Handler(Looper.getMainLooper()))
    }

    fun unregister() = connectivity.unregisterNetworkCallback(callback)

    override fun localInterfaces(): List<LocalInterface> = addresses

    override fun wantsBindSocket() = true

    /**
     * So that packets leave by Wi-Fi even when mobile data is the default network. Without it
     * there is no socket. Runs on a core thread.
     */
    override fun bindSocket(fd: Int): Boolean {
        val current = network ?: return false
        return try {
            // A duplicate: closing it leaves the core's descriptor open.
            ParcelFileDescriptor.fromFd(fd).use { current.bindSocket(it.fileDescriptor) }
            true
        } catch (_: IOException) {
            false
        } catch (_: RuntimeException) {
            false
        }
    }

    private fun update() {
        val current = network?.takeIf { it in links } ?: links.keys.firstOrNull()
        val link = links[current]
        val new = link?.linkAddresses.orEmpty().map {
            LocalInterface(
                name = link?.interfaceName.orEmpty(),
                ip = it.address.hostAddress.orEmpty().substringBefore('%'),
                prefixLen = it.prefixLength.toUByte(),
            )
        }.sortedWith(compareBy({ it.name }, { it.ip }))
        val old = target?.takeIf { it.network == current }?.address
        val address = bindAddress(link?.linkAddresses.orEmpty().map { it.address }, old)
        val newTarget = if (current != null && address != null) WifiTarget(current, address) else null
        val changed = new != addresses || newTarget != target
        network = current
        addresses = new
        target = newTarget
        if (changed) onChange?.invoke()
    }
}

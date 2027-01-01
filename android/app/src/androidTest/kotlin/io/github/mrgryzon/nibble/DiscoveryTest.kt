// SPDX-License-Identifier: GPL-3.0-or-later
package io.github.mrgryzon.nibble

import android.net.ConnectivityManager
import android.net.Network
import android.net.NetworkCapabilities
import android.net.nsd.NsdManager
import android.net.nsd.NsdServiceInfo
import android.os.Build
import android.os.Process
import io.github.mrgryzon.nibble.core.ffi.FileAccess
import io.github.mrgryzon.nibble.core.ffi.CoreStatus
import io.github.mrgryzon.nibble.core.ffi.DeviceKind
import io.github.mrgryzon.nibble.core.ffi.DiscoveryEvent
import io.github.mrgryzon.nibble.core.ffi.PeerGrants
import io.github.mrgryzon.nibble.core.ffi.PeerInfo
import io.github.mrgryzon.nibble.core.ffi.PeerState
import io.github.mrgryzon.nibble.core.ffi.ReceiveMode
import io.github.mrgryzon.nibble.core.ffi.SendMode
import java.net.DatagramSocket
import java.net.Inet4Address
import java.net.InetSocketAddress
import java.net.NetworkInterface
import java.util.concurrent.ConcurrentHashMap
import java.util.concurrent.CopyOnWriteArrayList
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.delay
import kotlinx.coroutines.runBlocking
import kotlinx.coroutines.withContext
import org.junit.After
import org.junit.Assert.assertEquals
import org.junit.Assert.assertNotEquals
import org.junit.Assert.assertNull
import org.junit.Assert.assertSame
import org.junit.Assert.assertTrue
import org.junit.Assume.assumeTrue
import org.junit.Before
import org.junit.Test

/** The emulator's Wi-Fi address, empty while there is none. It differs between images. */
internal val WIFI_ADDRESS: String
    get() = NetworkInterface.getByName("wlan0")?.inetAddresses?.toList()
        ?.firstOrNull { it is Inet4Address }?.hostAddress.orEmpty()

/** The same as `/proc/net/udp` writes it. */
internal val WIFI_HEX: String
    get() = WIFI_ADDRESS.split('.').reversed().joinToString("") { "%02X".format(it.toInt()) }

private fun manager() = context.getSystemService(NsdManager::class.java)

internal fun wifi(on: Boolean) =
    shell("cmd wifi set-wifi-enabled ${if (on) "enabled" else "disabled"}")

/** Until the system has taken the Wi-Fi network down: a test after us must not get the old one. */
@Suppress("DEPRECATION") // allNetworks is enough for a test.
internal suspend fun awaitWifiGone() {
    val connectivity = context.getSystemService(ConnectivityManager::class.java)
    await("Wi-Fi gone") {
        connectivity.allNetworks.none {
            connectivity.getNetworkCapabilities(it)
                ?.hasTransport(NetworkCapabilities.TRANSPORT_WIFI) == true
        }
    }
}

/** The local addresses (`hex address:hex port`) of this app's UDP sockets. */
internal fun udpSockets(): List<String> {
    val table = shell("cat /proc/net/udp /proc/net/udp6")
    assertTrue("cannot read the socket table", "local_address" in table)
    return table.lines().map { it.trim().split(Regex("\\s+")) }
        .filter { it.size > 7 && it[7] == Process.myUid().toString() }
        .map { it[1] }
}

private fun socketsOn(port: Int) = udpSockets().filter { it.endsWith(":%04X".format(port)) }

private suspend fun listeningPort(): Int {
    val status = assertRunning().status.value as CoreStatus.Started
    assertEquals(WIFI_ADDRESS, status.localAddress.substringBeforeLast(':'))
    return status.localAddress.substringAfterLast(':').toInt()
}

private suspend fun awaitNoWifi() {
    await("waiting for Wi-Fi") { SyncService.state.value == SyncState.NoWifi }
}

private suspend fun assertNotListening(port: Int) {
    assertTrue(socketsOn(port).toString(), socketsOn(port).isEmpty())
    onMain {
        assertTrue(!checkNotNull(NodeRunner.node).isRunning())
        assertNull(NodeRunner.nsd?.advertised)
        assertEquals(false, NodeRunner.nsd?.browsing)
    }
}

/** Another app's view of the network: registers and finds services. */
internal class Client {
    private val registrations = mutableListOf<Pair<NsdManager, NsdManager.RegistrationListener>>()
    private var registrar = manager()
    private var discovery: NsdManager.DiscoveryListener? = null
    val found = ConcurrentHashMap<String, NsdServiceInfo>()

    suspend fun register(
        network: Network,
        name: String,
        port: Int,
        version: String = "1",
        type: String = "_nibble._udp",
        attributes: Map<String, String> = mapOf("v" to version),
    ) {
        val info = NsdServiceInfo()
        info.serviceName = name
        info.serviceType = type
        info.port = port
        // API 30-32 cannot say which network.
        if (NsdCompat.device().perNetwork) info.network = network
        attributes.forEach { (key, value) -> info.setAttribute(key, value) }
        var done = false
        val listener = object : NsdManager.RegistrationListener {
            override fun onServiceRegistered(serviceInfo: NsdServiceInfo) {
                context.mainExecutor.execute { done = true }
            }

            override fun onRegistrationFailed(serviceInfo: NsdServiceInfo, errorCode: Int) {
                context.mainExecutor.execute { done = true }
            }

            override fun onServiceUnregistered(serviceInfo: NsdServiceInfo) = Unit

            override fun onUnregistrationFailed(serviceInfo: NsdServiceInfo, errorCode: Int) = Unit
        }
        // Without an executor, which API 30 does not have: the answer comes on a system thread.
        // Older systems take about ten requests from one manager, and a new context has its own.
        if (registrations.size % 8 == 7) {
            registrar = context.createPackageContext(context.packageName, 0)
                .getSystemService(NsdManager::class.java)
        }
        registrar.registerService(info, NsdManager.PROTOCOL_DNS_SD, listener)
        registrations += registrar to listener
        await("registration of $name") { done }
    }

    fun unregisterAll() {
        registrations.forEach { (manager, listener) ->
            runCatching { manager.unregisterService(listener) }
        }
        registrations.clear()
    }

    /** Finds and resolves what there is. */
    fun browse(type: String = "_nibble._udp") {
        val listener = object : NsdManager.DiscoveryListener {
            override fun onServiceFound(serviceInfo: NsdServiceInfo) = resolve(serviceInfo)

            override fun onServiceLost(serviceInfo: NsdServiceInfo) {
                found.remove(serviceInfo.serviceName)
            }

            override fun onDiscoveryStarted(serviceType: String) = Unit

            override fun onDiscoveryStopped(serviceType: String) = Unit

            override fun onStartDiscoveryFailed(serviceType: String, errorCode: Int) = Unit

            override fun onStopDiscoveryFailed(serviceType: String, errorCode: Int) = Unit
        }
        manager().discoverServices(type, NsdManager.PROTOCOL_DNS_SD, listener)
        discovery = listener
    }

    @Suppress("DEPRECATION") // Once is enough here.
    private fun resolve(info: NsdServiceInfo) {
        manager().resolveService(
            info,
            object : NsdManager.ResolveListener {
                override fun onServiceResolved(serviceInfo: NsdServiceInfo) {
                    found[serviceInfo.serviceName] = serviceInfo
                }

                override fun onResolveFailed(serviceInfo: NsdServiceInfo, errorCode: Int) {
                    if (errorCode == NsdManager.FAILURE_ALREADY_ACTIVE) resolve(serviceInfo)
                }
            },
        )
    }

    fun close() {
        discovery?.let(manager()::stopServiceDiscovery)
        unregisterAll()
    }
}

private fun offlinePeer() = PeerInfo(
    id = "peer",
    name = "peer",
    kind = DeviceKind.DESKTOP,
    fingerprint = "",
    fingerprintShort = "",
    state = PeerState.OFFLINE,
    lastSeenUnix = null,
    pairedAtUnix = 0u,
    files = FileAccess.SAVE,
    browse = false,
    mayBrowse = null,
    grants = PeerGrants(SendMode.AUTO, ReceiveMode.AUTO, sendSensitive = false, receiveSensitive = false),
)

/** Whether the app holds its multicast lock, which only older systems need. */
private fun multicastLocked() = "nibble-nsd" in
    shell("dumpsys wifi").substringAfter("Multicast Locks held:").substringBefore("Dump of ")

/** The Wi-Fi network, once it has its address. */
internal suspend fun awaitWifi(): Network {
    val wifi = WifiInterfaces(context)
    onMain { wifi.register() }
    try {
        await("Wi-Fi") { wifi.target?.address == WIFI_ADDRESS }
        return onMain { checkNotNull(wifi.target).network }
    } finally {
        onMain { wifi.unregister() }
    }
}

/** The service's network following, advertising and browsing, on the emulator. */
class DiscoveryTest {
    private var wanted = true
    private val client = Client()

    @Before
    fun setUp() = runBlocking {
        wanted = syncWanted(context)
        assertStopped()
    }

    @After
    fun tearDown() = runBlocking {
        wifi(true)
        onMain { client.close() }
        saveSyncWanted(context, wanted)
        request(false)
        assertStopped()
        awaitWifi()
        Unit
    }

    @Test
    fun listensOnTheWifiAddressOnly() = runBlocking {
        request(true)
        val port = listeningPort()
        assertEquals(listOf("$WIFI_HEX:%04X".format(port)), socketsOn(port))
    }

    @Test
    fun wifiOffAndOn() = runBlocking {
        request(true)
        val port = listeningPort()
        val node = assertRunning()
        val id = node.identity().deviceId

        wifi(false)
        awaitNoWifi()
        assertNotListening(port)

        wifi(true)
        assertSame(node, assertRunning())
        assertEquals(port, listeningPort())
        assertEquals(id, node.identity().deviceId)
    }

    @Test
    fun quickOffAndOn() = runBlocking {
        request(true)
        val port = listeningPort()
        repeat(3) {
            wifi(false)
            delay(200)
            wifi(true)
        }
        delay(1000)
        awaitWifi()
        // The old network must be gone before "Running" says anything.
        delay(2000)
        assertEquals(port, listeningPort())
    }

    @Test
    fun stopDuringANetworkChange() = runBlocking {
        request(true)
        val port = listeningPort()
        wifi(false)
        request(false)
        assertStopped()
        assertTrue(socketsOn(port).isEmpty())
        awaitWifiGone()
        wifi(true)
        awaitWifi()
        assertStopped()
    }

    @Test
    fun startsWithoutWifi() = runBlocking {
        wifi(false)
        awaitWifiGone()
        request(true)
        awaitNoWifi()
        assertTrue(udpSockets().toString(), udpSockets().none { it.startsWith("0".repeat(32)) })
        onMain { assertTrue(!checkNotNull(NodeRunner.node).isRunning()) }
        wifi(true)
        listeningPort()
        Unit
    }

    @Test
    fun advertisesItsPort() = runBlocking {
        requireLocalNetwork()
        request(true)
        val port = listeningPort()
        await("the advertisement") { NodeRunner.nsd?.advertised != null }
        val name = onMain { checkNotNull(NodeRunner.nsd?.advertised).instance }
        assertEquals(16, name.length)
        onMain { client.browse() }
        await("the service") { client.found[name]?.port == port }
        val attributes = checkNotNull(client.found[name]).attributes
        assertEquals(setOf("v"), attributes.keys)
        assertEquals("1", attributes["v"]?.decodeToString())

        request(false)
        assertStopped()
        await("the service gone") { !client.found.containsKey(name) }
    }

    @Test
    fun findsAPairedDeviceAtItsNewPort() = runBlocking {
        requireLocalNetwork()
        val network = awaitWifi()
        request(true)
        assertRunning()
        val other = OtherDevice.start(bind = WIFI_ADDRESS)
        var blocker: DatagramSocket? = null
        try {
            fun connected() =
                NodeRunner.peers.value.any { it.state == PeerState.CONNECTED }
            val link = other.openWindow()
            onMain { NodeRunner.pair(link) }
            await("connected") { connected() }
            onMain { NodeRunner.dismissPairing() }

            val old = other.port
            other.stop()
            await("disconnected") { !connected() }
            other.forgetAddresses()
            // Busy, so that the node takes another port: the cached address is wrong.
            blocker = DatagramSocket(InetSocketAddress(WIFI_ADDRESS, old))
            other.open()
            assertNotEquals(old, other.port)
            delay(3000)
            assertTrue("found without discovery", !onMain { connected() })

            val advertisement = checkNotNull(other.advertisement)
            client.register(network, advertisement.instance, advertisement.port.toInt())
            await("found again") { connected() }
        } finally {
            blocker?.close()
            other.close()
            request(true)
            onMain { NodeRunner.peers.value.forEach { NodeRunner.unpair(it.id) } }
            await("no peers") { NodeRunner.peers.value.isEmpty() }
        }
    }

    /** Run with `-e grant false`: Android 17 would turn the browse into a picker request. */
    @Test
    fun doesNotBrowseWithoutThePermission() = runBlocking {
        assumeTrue("needs ACCESS_LOCAL_NETWORK to be missing", localNetworkBlocked(context))
        val network = awaitWifi()
        onMain {
            val nsd = Nsd(context)
            nsd.network = network
            nsd.peers(listOf(offlinePeer()))
            nsd.postBrowsing(true)
            nsd.allowed()
            assertTrue(!nsd.browsing)
            nsd.close()
        }
    }

    @Test
    fun resolvesAndLimitsWhatIsAnnounced() = runBlocking { announcements(NsdCompat.device()) }

    /** The path of older systems, `resolveService` one at a time. */
    @Test
    fun resolvesOneAtATime() = runBlocking {
        announcements(NsdCompat.device().copy(serviceInfoCallback = false))
    }

    private suspend fun announcements(compat: NsdCompat) {
        requireLocalNetwork()
        val network = awaitWifi()
        val events = CopyOnWriteArrayList<DiscoveryEvent>()
        fun resolved(name: String) =
            events.filterIsInstance<DiscoveryEvent.Resolved>().filter { it.instance == name }
        val nsd = onMain { Nsd(context, compat) }
        try {
            val good = "abcdefghijklmnop"
            val otherVersion = "bbcdefghijklmnop"
            client.register(network, good, 50_001)
            client.register(network, otherVersion, 50_002, version = "2")
            client.register(network, "Not a tag", 50_003)
            onMain {
                nsd.report = { events.add(it) }
                nsd.network = network
                nsd.peers(listOf(offlinePeer()))
                nsd.postBrowsing(true)
            }
            await("the good one") { resolved(good).isNotEmpty() }
            assertTrue(resolved(good).toString(), "$WIFI_ADDRESS:50001" in resolved(good)[0].addrs)

            // Port 0 is refused by some systems.
            runCatching { client.register(network, "cbcdefghijklmnop", 0) }
            repeat(40) {
                val suffix = "${'a' + it / 26}${'a' + it % 26}"
                client.register(network, "rubbishrubbish$suffix", 50_100 + it)
            }
            delay(5000)
            onMain {
                assertEquals(32, nsd.followed.size)
                assertTrue(nsd.followed.toString(), nsd.followed.all(::isTagName))
                assertTrue(nsd.browsing)
            }
            if (Build.VERSION.SDK_INT < 34) assertTrue("no multicast lock", multicastLocked())
            assertTrue(resolved(otherVersion).isEmpty())
            assertTrue(resolved("Not a tag").isEmpty())
            assertTrue(resolved("cbcdefghijklmnop").isEmpty())

            client.unregisterAll()
            await("lost") { DiscoveryEvent.Lost(good) in events }
            await("all gone") { nsd.followed.isEmpty() }

            // Nobody to find any more.
            onMain { nsd.peers(emptyList()) }
            onMain { assertTrue(!nsd.browsing) }
            assertTrue("multicast lock kept", !multicastLocked())
        } finally {
            onMain { nsd.close() }
        }
    }
}

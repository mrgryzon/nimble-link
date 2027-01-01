// SPDX-License-Identifier: GPL-3.0-or-later
package io.github.mrgryzon.nibble

import android.Manifest
import android.app.Activity
import android.app.Notification
import android.app.NotificationManager
import android.net.ConnectivityManager
import android.net.Network
import android.net.NetworkCapabilities
import android.os.Build
import android.view.KeyEvent
import io.github.mrgryzon.nibble.core.ffi.PeerState
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.runBlocking
import kotlinx.coroutines.withContext
import kotlinx.coroutines.withTimeout
import org.junit.After
import org.junit.Assert.assertEquals
import org.junit.Assert.assertNull
import org.junit.Assert.assertSame
import org.junit.Assert.assertTrue
import org.junit.Assume.assumeTrue
import org.junit.Before
import org.junit.FixMethodOrder
import org.junit.Test
import org.junit.runners.MethodSorters

/** The emulator's Wi-Fi, as Android gives its name. */
private const val EMULATOR_WIFI = "\"AndroidWifi\""

/** Local addresses of this app's listening TCP sockets. */
private fun tcpListeners(): List<String> {
    val table = shell("cat /proc/net/tcp /proc/net/tcp6")
    assertTrue("cannot read the socket table", "local_address" in table)
    return table.lines().map { it.trim().split(Regex("\\s+")) }
        .filter { it.size > 7 && it[7] == android.os.Process.myUid().toString() && it[3] == "0A" }
        .map { it[1] }
}

private fun on(port: Int, sockets: List<String>) = sockets.filter { it.endsWith(":%04X".format(port)) }

private fun assertListening(port: Int) {
    assertEquals(1, on(port, udpSockets()).size)
    assertEquals(1, on(port, tcpListeners()).size)
}

/** For the node's port of before: the other device of a test has sockets of its own. */
private fun assertClosed(port: Int) {
    assertEquals(emptyList<String>(), on(port, udpSockets()))
    assertEquals(emptyList<String>(), on(port, tcpListeners()))
}

/** Only with no other device in the process. */
private fun assertNothingOnWifi() {
    val all = udpSockets() + tcpListeners()
    assertEquals(emptyList<String>(), all.filter { WIFI_HEX in it.substringBefore(':') })
}

private suspend fun silent(why: Silence) {
    await("silent: $why") {
        NodeRunner.idle && (SyncService.state.value as? SyncState.Silent)?.why == why
    }
    onMain { assertNull(NodeRunner.nsd?.advertised) }
}

private suspend fun port(): Int {
    await("running") { NodeRunner.idle && SyncService.state.value is SyncState.Running }
    val diagnostics = onMain { checkNotNull(NodeRunner.snapshot()).second }
    return checkNotNull(diagnostics.localAddress).substringAfterLast(':').toInt()
}

private fun set(where: Where, vararg networks: String) {
    saveChosenNetworks(context, networks.toSet())
    saveWhereToSync(context, where)
}

private fun browsing() = NodeRunner.nsd?.browsing == true

private fun connected(other: OtherDevice) =
    NodeRunner.peers.value.any { it.id == other.id && it.state == PeerState.CONNECTED }

// The sync service's own: a test before this one may have left others.
private fun notificationText(): String? = context.getSystemService(NotificationManager::class.java)
    .activeNotifications.firstOrNull { it.tag == null && it.id == 1 }?.notification?.extras
    ?.getCharSequence(Notification.EXTRA_TEXT)?.toString()

/**
 * "Where to sync" on the emulator. The order matters for one test only: a permission cannot be
 * taken back without ending the process, so the test without it runs first.
 */
@FixMethodOrder(MethodSorters.NAME_ASCENDING)
class WhereToSyncTest {
    private var wanted = true
    private var other: OtherDevice? = null
    private var activity: Activity? = null

    @Before
    fun setUp() = runBlocking {
        requireLocalNetwork()
        if (Build.VERSION.SDK_INT >= 33) grant(Manifest.permission.POST_NOTIFICATIONS)
        wanted = syncWanted(context)
        assertStopped()
        saveSyncWanted(context, true)
        onMain { set(Where.EVERY) }
    }

    @After
    fun tearDown() = runBlocking {
        activity?.let { opened -> onMain { opened.finish() } }
        wifi(true)
        shell("cmd location set-location-enabled true")
        onMain { set(Where.EVERY) }
        other?.close()
        saveSyncWanted(context, true)
        request(true)
        await("running") { SyncService.state.value is SyncState.Running }
        onMain {
            NodeRunner.dismissPairing()
            NodeRunner.peers.value.forEach { NodeRunner.unpair(it.id) }
        }
        await("no peers") { NodeRunner.peers.value.isEmpty() }
        saveSyncWanted(context, wanted)
        request(false)
        assertStopped()
    }

    private fun grant(permission: String) =
        instrumentation.uiAutomation.grantRuntimePermission(context.packageName, permission)

    private fun allowLocation() {
        shell("cmd location set-location-enabled true")
        grant(Manifest.permission.ACCESS_COARSE_LOCATION)
        grant(Manifest.permission.ACCESS_FINE_LOCATION)
        grant(Manifest.permission.ACCESS_BACKGROUND_LOCATION)
    }

    /** Paired while syncing everywhere. */
    private suspend fun paired(): OtherDevice {
        request(true)
        assertRunning()
        val started = OtherDevice.start()
        other = started
        pairWith(started)
        return started
    }

    @Test
    fun a_withoutThePermissionChosenIsSilentAndSaysSo() = runBlocking {
        assumeTrue("needs a run without location access", !backgroundLocationGranted(context))
        onMain { set(Where.CHOSEN, EMULATOR_WIFI) }
        request(true)
        silent(Silence.NO_PERMISSION)
        assertNothingOnWifi()
        onMain { assertTrue(!browsing()) }
        await("the notification") { notificationText() == text(R.string.silent_no_permission) }

        activity = openMain()
        assertShown(text(R.string.silent_no_permission))
        // The setup list does not ask for it.
        assertTrue(!shown(text(R.string.where_permission_why)))
        tap(text(R.string.action_change_where))
        assertShown(text(R.string.where_permission_why))
        assertShown(text(R.string.action_allow))
        Unit
    }

    @Test
    fun chosenFollowsTheListAtOnce() = runBlocking {
        allowLocation()
        request(true)
        val node = assertRunning()
        val before = port()

        onMain { set(Where.CHOSEN) }
        silent(Silence.NOT_CHOSEN)
        assertClosed(before)
        assertNothingOnWifi()
        await("the name") { NodeRunner.networkName.value == EMULATOR_WIFI }

        activity = openMain()
        tap(text(R.string.action_change_where))
        assertShown(text(R.string.where_empty))
        tap(text(R.string.where_add))
        val listening = port()
        assertListening(listening)
        await("the advertisement") { NodeRunner.nsd?.advertised != null }
        assertShown(text(R.string.where_current_chosen))

        tap(text(R.string.action_remove))
        silent(Silence.NOT_CHOSEN)
        assertClosed(listening)
        // Another network in the list changes nothing.
        onMain { set(Where.CHOSEN, "\"elsewhere\"") }
        silent(Silence.NOT_CHOSEN)
        // The page reads the list when it opens.
        instrumentation.sendKeyDownUpSync(KeyEvent.KEYCODE_BACK)
        idle()
        // The title of the page and the button on the main one read the same.
        assertShown(text(R.string.devices))
        tap(text(R.string.action_change_where))
        assertShown(text(R.string.where_other))
        onMain { assertSame(node, NodeRunner.node) }
    }

    @Test
    fun locationOffIsSilentAndSaysSo() = runBlocking {
        allowLocation()
        onMain { set(Where.CHOSEN, EMULATOR_WIFI) }
        request(true)
        val before = port()

        shell("cmd location set-location-enabled false")
        silent(Silence.LOCATION_OFF)
        assertClosed(before)
        activity = openMain()
        tap(text(R.string.action_change_where))
        assertShown(text(R.string.action_location_settings))

        shell("cmd location set-location-enabled true")
        assertListening(port())
    }

    @Test
    fun foundIsSilentUntilAPairedDeviceAnnouncesItself() = runBlocking {
        val pc = paired()
        val before = port()
        val client = Client()
        try {
            onMain { set(Where.FOUND) }
            silent(Silence.WAITING)
            assertClosed(before)
            await("browsing") { browsing() }
            await("the other sees it gone") { pc.peers.value.none { it.state == PeerState.CONNECTED } }

            val network = wifiNetwork()
            val advertisement = checkNotNull(pc.advertisement)
            client.register(network, advertisement.instance, advertisement.port.toInt())
            await("open again") { SyncService.state.value is SyncState.Running && connected(pc) }

            // Another network, or the same one again: silent until seen there.
            onMain { client.unregisterAll() }
            wifi(false)
            await("no Wi-Fi") { SyncService.state.value == SyncState.NoWifi }
            wifi(true)
            silent(Silence.WAITING)
        } finally {
            onMain { client.close() }
        }
    }

    @Test
    fun foundWithoutDevicesAndEvery() = runBlocking {
        onMain { set(Where.FOUND) }
        request(true)
        silent(Silence.WAITING)
        assertNothingOnWifi()
        onMain { set(Where.EVERY) }
        assertListening(port())
        await("the advertisement") { NodeRunner.nsd?.advertised != null }
    }

    @Test
    fun chosenAfterWifiOffAndOnAndARestart() = runBlocking {
        allowLocation()
        for ((list, open) in listOf(EMULATOR_WIFI to true, "\"elsewhere\"" to false)) {
            suspend fun there() {
                if (open) assertListening(port()) else silent(Silence.NOT_CHOSEN)
                if (!open) assertNothingOnWifi()
            }
            onMain { set(Where.CHOSEN, list) }
            request(true)
            there()
            wifi(false)
            await("no Wi-Fi") { SyncService.state.value == SyncState.NoWifi }
            wifi(true)
            there()
            request(false)
            assertStopped()
            request(true)
            there()
        }
    }

    @Test
    fun whatIsSentWhileSilentGoesOutLater() = runBlocking {
        allowLocation()
        val pc = paired()
        onMain { set(Where.CHOSEN) }
        silent(Silence.NOT_CHOSEN)
        val result = withContext(Dispatchers.Main) {
            NodeRunner.send(context) { ClipContent.Text("kept while silent") }
        }
        assertEquals(SendResult.Silent(kept = true), result)
        assertTrue(pc.received.tryReceive().isFailure)

        onMain { set(Where.CHOSEN, EMULATOR_WIFI) }
        assertEquals("kept while silent", withTimeout(WAIT) { pc.received.receive() })
    }

    @Test
    fun pairingWorksWhileSilent() = runBlocking {
        onMain { set(Where.FOUND) }
        request(true)
        silent(Silence.WAITING)
        val pc = OtherDevice.start()
        other = pc

        activity = openMain()
        addDevice(R.string.pair_show)
        await("our code") { NodeRunner.pairing.value is PairingState.Window }
        await("open for it") { SyncService.state.value is SyncState.Running }
        val link = (NodeRunner.pairing.value as PairingState.Window).link
        assertTrue("not the Wi-Fi address in the code", WIFI_ADDRESS in link)
        // The status has changed; the code is still there.
        assertShown(text(R.string.show_hint))
        pc.pair(link)
        await("paired") { NodeRunner.pairing.value is PairingState.Success }
        onMain { NodeRunner.dismissPairing() }
        silent(Silence.WAITING)
    }

    private suspend fun wifiNetwork(): Network {
        val connectivity = context.getSystemService(ConnectivityManager::class.java)
        var found: Network? = null
        await("Wi-Fi") {
            @Suppress("DEPRECATION")
            found = connectivity.allNetworks.find {
                connectivity.getNetworkCapabilities(it)
                    ?.hasTransport(NetworkCapabilities.TRANSPORT_WIFI) == true
            }
            found != null
        }
        return checkNotNull(found)
    }
}

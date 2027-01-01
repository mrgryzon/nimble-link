// SPDX-License-Identifier: GPL-3.0-or-later
package io.github.mrgryzon.nibble

import android.app.Activity
import android.net.Network
import android.view.KeyEvent
import android.view.WindowManager
import io.github.mrgryzon.nibble.core.ffi.PairFailure
import io.github.mrgryzon.nibble.core.ffi.PairingUpdate
import io.github.mrgryzon.nibble.core.ffi.PeerState
import kotlin.time.Duration.Companion.seconds
import kotlinx.coroutines.runBlocking
import org.junit.After
import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertNotEquals
import org.junit.Assert.assertTrue
import org.junit.Before
import org.junit.Test

private const val PAIRING_SERVICE = "_nibble-pair._udp"

private fun wrongFor(code: String) = code.replaceFirstChar { (((it - '0') + 1) % 10).toString() }

/** Pairing with an 8-digit code, through the screens, with a second node as the other device. */
class CodePairingTest {
    private var wanted = true
    private lateinit var other: OtherDevice
    private lateinit var network: Network
    private var activity: Activity? = null
    private val client = Client()

    @Before
    fun setUp() = runBlocking {
        requireLocalNetwork()
        wanted = syncWanted(context)
        assertStopped()
        network = awaitWifi()
        saveSyncWanted(context, true)
        request(true)
        assertRunning()
        other = OtherDevice.start(bind = WIFI_ADDRESS)
    }

    @After
    fun tearDown() = runBlocking {
        // Also runs when setUp was skipped.
        if (!::other.isInitialized) return@runBlocking
        closeApp()
        onMain { client.close() }
        other.close()
        saveWhereToSync(context, Where.EVERY)
        saveSyncWanted(context, true)
        request(true)
        assertRunning()
        onMain {
            NodeRunner.whereChanged()
            NodeRunner.dismissPairing()
            NodeRunner.peers.value.forEach { NodeRunner.unpair(it.id) }
        }
        await("no peers") { NodeRunner.peers.value.isEmpty() }
        saveSyncWanted(context, wanted)
        request(false)
        assertStopped()
    }

    private suspend fun open() {
        activity = openMain()
    }

    private suspend fun closeApp() {
        val opened = activity ?: return
        activity = null
        onMain { opened.finish() }
        await("the window gone") { opened.isDestroyed }
    }

    private fun back() {
        instrumentation.sendKeyDownUpSync(KeyEvent.KEYCODE_BACK)
        idle()
    }

    private suspend fun secure() = onMain {
        checkNotNull(activity).window.attributes.flags and WindowManager.LayoutParams.FLAG_SECURE != 0
    }

    private fun pairing() = NodeRunner.pairing.value

    /** The button follows the field a moment later than the field follows the typing. */
    private suspend fun pair() {
        assertTrue("\"Pair\" stays disabled", until(20.seconds) { enabled(text(R.string.action_pair)) })
        tap(text(R.string.action_pair))
    }

    private suspend inline fun <reified T : PairingState> state(): T {
        await(T::class.java.simpleName + ", is " + pairing()) { pairing() is T }
        return pairing() as T
    }

    /** From the main page to the code. */
    private suspend fun showCode(): PairingState.CodeWindow {
        addDevice(R.string.pair_show)
        state<PairingState.Window>()
        tap(text(R.string.action_show_digits))
        return state<PairingState.CodeWindow>()
    }

    private suspend fun connected() = await("connected") {
        NodeRunner.peers.value.any { it.id == other.id && it.state == PeerState.CONNECTED }
    }

    /** What the other device announces while it shows its code. */
    private suspend fun announce() {
        val advertisement = checkNotNull(other.codeAdvertisement)
        client.register(
            network,
            advertisement.instance,
            advertisement.port.toInt(),
            type = PAIRING_SERVICE,
            attributes = advertisement.txt.mapValues { it.value.decodeToString() },
        )
    }

    /** Not "one is found": the system may still remember an announcement of an earlier run. */
    private fun foundOther(): Boolean {
        val instance = checkNotNull(other.codeAdvertisement).instance
        return NodeRunner.found.value.any { it.instance == instance }
    }

    private suspend fun awaitAnnounced(on: Boolean) = await("announced: $on") {
        (NodeRunner.nsd?.pairingAdvertised != null) == on
    }

    private suspend fun awaitBrowsing(on: Boolean) = await("browsing: $on") {
        NodeRunner.nsd?.pairingBrowsing == on
    }

    @Test
    fun weShowACodeAndTheOtherDeviceEntersIt() = runBlocking {
        open()
        val window = showCode()
        assertTrue(secure())
        // The page may be drawn after the state changes.
        await("the digits read out") { described(spelled(window.code)) }
        assertFalse(shown(window.code))
        assertShown(text(R.string.code_hint))
        assertShown(text(R.string.code_shown_as, checkNotNull(NodeRunner.ownName())))
        assertShown(text(R.string.code_address, checkNotNull(window.address)))
        assertTrue(window.address!!.startsWith("$WIFI_ADDRESS:"))

        awaitAnnounced(true)
        val instance = checkNotNull(NodeRunner.nsd?.pairingAdvertised)
        onMain { client.browse(PAIRING_SERVICE) }
        await("the service") { client.found.containsKey(instance) }
        val service = checkNotNull(client.found[instance])
        assertEquals(window.address!!.substringAfterLast(':').toInt(), service.port)
        assertEquals(setOf("v", "n", "k"), service.attributes.keys)
        assertEquals("2", service.attributes["v"]?.decodeToString())
        assertEquals(NodeRunner.ownName(), service.attributes["n"]?.decodeToString())
        assertTrue(service.attributes["k"]?.decodeToString() in listOf("phone", "tablet"))

        other.enter(window.code, window.address!!)
        val paired = state<PairingState.Success>().info
        assertEquals(other.id, paired.deviceId)
        connected()
        awaitAnnounced(false)
        await("the service gone") { !client.found.containsKey(instance) }
        tap(text(R.string.action_done))
        assertTrue("still secure", until(20.seconds) { !secure() })
        // After success the main page, not "Add device".
        assertShown(text(R.string.devices))
    }

    @Test
    fun aWrongCodeGivesANewOneAndTheThirdLocks() = runBlocking {
        open()
        var window = showCode()
        repeat(3) { attempt ->
            val used = window.code
            other.enter(wrongFor(used), window.address!!)
            assertEquals(PairFailure.WrongCode, other.next<PairingUpdate.InitiatorFailed>().reason)
            if (attempt < 2) {
                await("a new code") {
                    (pairing() as? PairingState.CodeWindow)?.let { it.code != used && it.renewed } == true
                }
                window = pairing() as PairingState.CodeWindow
                assertShown(text(R.string.code_renewed))
            }
        }
        val locked = state<PairingState.Locked>()
        assertTrue(locked.toString(), locked.until > android.os.SystemClock.elapsedRealtime())
        awaitAnnounced(false)
        // The link works at once.
        tap(text(R.string.action_show_qr))
        state<PairingState.Window>()
        // And the lockout is still there for a code.
        tap(text(R.string.action_show_digits))
        state<PairingState.Locked>()
        assertTrue(NodeRunner.peers.value.isEmpty())
    }

    @Test
    fun switchingBetweenQrAndCodeIsNoFailure() = runBlocking {
        open()
        val first = showCode()
        tap(text(R.string.action_show_qr))
        state<PairingState.Window>()
        awaitAnnounced(false)
        tap(text(R.string.action_show_digits))
        val second = state<PairingState.CodeWindow>()
        assertNotEquals(first.code, second.code)
        awaitAnnounced(true)
        // The replaced window's code no longer works.
        other.enter(first.code, second.address!!)
        assertEquals(PairFailure.WrongCode, other.next<PairingUpdate.InitiatorFailed>().reason)
        tap(text(R.string.action_show_qr))
        state<PairingState.Window>()
        awaitAnnounced(false)
    }

    @Test
    fun leavingTheShowPageClosesTheWindow() = runBlocking {
        open()
        val window = showCode()
        awaitAnnounced(true)
        shell("input keyevent KEYCODE_HOME")
        val ended = state<PairingState.WindowEnded>()
        assertFalse(ended.toString(), window.code in ended.toString())
        awaitAnnounced(false)
        other.enter(window.code, window.address!!)
        other.next<PairingUpdate.InitiatorFailed>()
        assertTrue(NodeRunner.peers.value.isEmpty())
    }

    @Test
    fun weEnterTheCodeOfADeviceFromTheList() = runBlocking {
        val shown = other.openCode()
        open()
        addDevice(R.string.pair_enter)
        assertShown(text(R.string.enter_empty))
        awaitBrowsing(true)
        assertTrue(secure())
        announce()
        await("found") { foundOther() }
        // One found device is not chosen for the user.
        assertFalse(shown(text(R.string.action_pair)))
        tap("Test PC")
        // Pasted with a space.
        enter(0, wrongFor(shown.code))
        await("grouped as typed") { fieldText(0) == wrongFor(shown.code) }
        pair()

        assertShown(text(R.string.fail_wrong_code))
        val renewed = other.next<PairingUpdate.Code>()
        assertTrue(renewed.renewed)
        // Still chosen once found again, and the field is empty.
        await("found again") { foundOther() }
        assertShown(text(R.string.action_pair))
        assertEquals("", fieldText(0))
        assertFalse(enabled(text(R.string.action_pair)))
        enter(0, renewed.code.take(7))
        assertFalse(enabled(text(R.string.action_pair)))
        enter(0, renewed.code)
        pair()
        assertEquals(other.id, state<PairingState.Success>().info.deviceId)
        connected()
        awaitBrowsing(false)
    }

    @Test
    fun weEnterTheCodeAtATypedAddress() = runBlocking {
        val shown = other.openCode()
        open()
        addDevice(R.string.pair_enter)
        tap(text(R.string.enter_by_address))
        enter(0, "nonsense")
        enter(1, shown.code)
        assertFalse(enabled(text(R.string.action_pair)))
        enter(0, "$WIFI_ADDRESS:${other.port}")
        pair()
        assertEquals(other.id, state<PairingState.Success>().info.deviceId)
        connected()
    }

    @Test
    fun aDeviceThatShowsNoCodeSaysWhy() = runBlocking {
        other.openWindow()
        open()
        addDevice(R.string.pair_enter)
        tap(text(R.string.enter_by_address))
        enter(0, "$WIFI_ADDRESS:${other.port}")
        enter(1, "12345678")
        pair()
        assertShown(text(R.string.fail_code_unsupported))
        assertEquals("$WIFI_ADDRESS:${other.port}", fieldText(0))
        assertEquals("", fieldText(1))
    }

    @Test
    fun findingRunsOnlyWhileTheListIsOnTheScreen() = runBlocking {
        other.openCode()
        open()
        assertEquals(false, NodeRunner.nsd?.pairingBrowsing)
        addDevice(R.string.pair_enter)
        awaitBrowsing(true)
        announce()
        await("found") { foundOther() }
        back()
        awaitBrowsing(false)
        assertTrue(NodeRunner.found.value.isEmpty())
        assertTrue("still secure", until(20.seconds) { !secure() })

        addDevice(R.string.pair_enter)
        awaitBrowsing(true)
        await("found anew") { NodeRunner.found.value.size == 1 }
        shell("input keyevent KEYCODE_HOME")
        awaitBrowsing(false)
    }

    /** "Where to sync" keeps the phone silent: both work while pairing. */
    @Test
    fun whileSilentBothWork() = runBlocking {
        saveWhereToSync(context, Where.FOUND)
        onMain { NodeRunner.whereChanged() }
        await("silent") { SyncService.state.value is SyncState.Silent }

        val shown = other.openCode()
        open()
        addDevice(R.string.pair_enter)
        awaitBrowsing(true)
        announce()
        await("found") { foundOther() }
        back()
        other.cancel()
        onMain { client.unregisterAll() }
        assertTrue(shown.addresses.isNotEmpty())

        val window = showCode()
        awaitAnnounced(true)
        other.enter(window.code, window.address!!)
        assertEquals(other.id, state<PairingState.Success>().info.deviceId)
    }
}

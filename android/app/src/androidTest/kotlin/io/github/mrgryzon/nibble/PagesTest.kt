// SPDX-License-Identifier: GPL-3.0-or-later
package io.github.mrgryzon.nibble

import android.app.Activity
import android.app.Instrumentation
import android.content.Intent
import android.os.Build
import android.provider.Settings
import android.view.KeyEvent
import android.view.WindowManager
import io.github.mrgryzon.nibble.core.NodeEvent
import io.github.mrgryzon.nibble.core.ffi.ReceiveMode
import io.github.mrgryzon.nibble.core.ffi.SendMode
import io.github.mrgryzon.nibble.core.ffi.Content
import io.github.mrgryzon.nibble.core.ffi.PeerGrants
import io.github.mrgryzon.nibble.core.ffi.PeerState
import io.github.mrgryzon.nibble.core.ffi.Sensitivity
import kotlinx.coroutines.CoroutineStart
import kotlinx.coroutines.async
import kotlinx.coroutines.flow.filterIsInstance
import kotlinx.coroutines.flow.first
import kotlinx.coroutines.runBlocking
import kotlinx.coroutines.withTimeout
import org.junit.After
import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Before
import org.junit.Test

/** Pairs [other] with the running app, and waits until both are connected. */
internal suspend fun pairWith(other: OtherDevice) {
    onMain { NodeRunner.openPairingWindow() }
    await("our code") { NodeRunner.pairing.value is PairingState.Window }
    other.pair((NodeRunner.pairing.value as PairingState.Window).link)
    await("connected") {
        NodeRunner.peers.value.any { it.id == other.id && it.state == PeerState.CONNECTED } &&
            other.peers.value.any { it.state == PeerState.CONNECTED }
    }
    onMain { NodeRunner.dismissPairing() }
}

/** The main, device and diagnostics pages, with a real node and a second one. */
class PagesTest {
    private var wanted = true
    private lateinit var other: OtherDevice
    private var activity: Activity? = null

    @Before
    fun setUp() = runBlocking {
        requireLocalNetwork()
        wanted = syncWanted(context)
        assertStopped()
        saveSyncWanted(context, true)
        request(true)
        assertRunning()
        other = OtherDevice.start()
        pairWith(other)
    }

    @After
    fun tearDown() = runBlocking {
        // Also runs when setUp was skipped.
        if (!::other.isInitialized) return@runBlocking
        closeApp()
        other.close()
        shell("cmd wifi set-wifi-enabled enabled")
        saveSyncWanted(context, true)
        request(true)
        assertRunning()
        onMain {
            NodeRunner.peers.value.forEach { NodeRunner.unpair(it.id) }
            Removals.lines.value.keys.toList().forEach { Removals.dismiss(context, it) }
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

    private fun grants() = NodeRunner.peers.value.single { it.id == other.id }.grants

    private suspend fun awaitGrants(what: String, condition: (PeerGrants) -> Boolean) =
        await(what) { condition(grants()) }

    @Test
    fun grantsReachTheCore() = runBlocking {
        open()
        tap("Test PC")
        tap(text(R.string.details))
        assertShown(NodeRunner.peers.value.single().fingerprint)
        tap(text(R.string.send_manual))
        awaitGrants("by hand") { it.send == SendMode.MANUAL && it.receive == ReceiveMode.AUTO }
        tap(text(R.string.send_never))
        awaitGrants("send off") { it.send == SendMode.NEVER && it.receive == ReceiveMode.AUTO }
        // Passwords go only where other text goes.
        tap(text(R.string.passwords))
        assertFalse(enabled(text(R.string.grant_send_passwords)))
        tap(text(R.string.receive_ask), under = text(R.string.grant_receive))
        awaitGrants("asking") { it.receive == ReceiveMode.ASK }
        tap(text(R.string.receive_never), under = text(R.string.grant_receive))
        awaitGrants("receive off") { it.send == SendMode.NEVER && it.receive == ReceiveMode.NEVER }
        back()
        menu(R.string.diagnostics)
        assertShown(text(R.string.why_both_off))
        assertShown(text(R.string.fact_port))
        assertShown(text(R.string.peer_connected) + "\n" + text(R.string.via_udp))
    }

    @Test
    fun twoChoicesMadeAtOnceBothStay() = runBlocking {
        open()
        tap("Test PC")
        val send = text(R.string.grant_send)
        val receive = text(R.string.grant_receive)
        repeat(5) {
            tapAtOnce(send to text(R.string.send_never), receive to text(R.string.receive_ask))
            awaitGrants("both changed") { it.send == SendMode.NEVER && it.receive == ReceiveMode.ASK }
            tapAtOnce(send to text(R.string.send_auto), receive to text(R.string.receive_auto))
            awaitGrants("both back") { it.send == SendMode.AUTO && it.receive == ReceiveMode.AUTO }
        }
    }

    @Test
    fun donationLinksOpenInTheBrowser() = runBlocking {
        open()
        menu(R.string.about)
        assertShown(text(R.string.about_donate_what))
        val links = mapOf(R.string.about_sponsors to SPONSORS, R.string.about_kofi to KOFI)
        for ((label, url) in links) {
            var opened: String? = null
            // Answers in place of the browser.
            val browser = object : Instrumentation.ActivityMonitor() {
                override fun onStartActivity(intent: Intent): Instrumentation.ActivityResult? {
                    if (intent.action != Intent.ACTION_VIEW) return null
                    opened = intent.dataString
                    return Instrumentation.ActivityResult(Activity.RESULT_OK, null)
                }
            }
            instrumentation.addMonitor(browser)
            try {
                tap(text(label))
                await("the link") { opened != null }
            } finally {
                instrumentation.removeMonitor(browser)
            }
            assertEquals(url, opened)
        }
    }

    @Test
    fun theLicencesPageOpensFromAbout() = runBlocking {
        open()
        menu(R.string.about)
        tap(text(R.string.licences))
        // Its first paragraph, as the build wrote it.
        val written = context.assets.open("third-party.txt").bufferedReader().use { it.readText() }
        assertShown(written.split("\n\n")[1])
        back()
        assertShown(text(R.string.about_donate_what))
    }

    /** "Add device" itself shows nothing secret and opens nothing; the four pages behind it do. */
    @Test
    fun addDeviceLeadsToProtectedPagesAndBack() = runBlocking {
        // Only on the main thread, where "await" asks.
        fun secure() = checkNotNull(activity).window.attributes.flags and
            WindowManager.LayoutParams.FLAG_SECURE != 0
        val ways = listOf(R.string.pair_scan, R.string.pair_enter, R.string.pair_show, R.string.pair_paste)
        suspend fun onAddDevice() {
            ways.forEach { assertShown(text(it)) }
            await("no protection") { !secure() }
            assertEquals(PairingState.Idle, NodeRunner.pairing.value)
        }
        open()
        tap(text(R.string.add_device))
        onAddDevice()
        for (way in ways) {
            tap(text(way))
            await("protected: ${text(way)}") { secure() }
            if (way == R.string.pair_show) {
                await("our code") { NodeRunner.pairing.value is PairingState.Window }
            }
            // The arrow of the top bar and the system's "back" do the same.
            if (way == R.string.pair_paste) back() else tapDescribed(text(R.string.back))
            onAddDevice()
        }
        tapDescribed(text(R.string.back))
        assertShown(text(R.string.devices))
        assertFalse(shown(text(R.string.pair_paste)))
    }

    @Test
    fun theOtherDeviceSeesThisPhonesName() = runBlocking {
        val set = Settings.Global.getString(context.contentResolver, Settings.Global.DEVICE_NAME)
        val name = set?.takeIf { it.isNotBlank() } ?: Build.MODEL
        assertEquals(name, checkNotNull(NodeRunner.node).identity().name)
        assertEquals(name, other.peers.value.single().name)
    }

    @Test
    fun aPasswordSwitchNeedsTheConfirmationAndReachesThePeer() = runBlocking {
        val before = grants()
        assertFalse(before.sendSensitive || before.receiveSensitive)
        other.setPeerGrants(
            checkNotNull(NodeRunner.node).identity().deviceId,
            PeerGrants(SendMode.AUTO, ReceiveMode.AUTO, sendSensitive = true, receiveSensitive = true),
        )
        open()
        tap("Test PC")
        assertShown(text(R.string.passwords_off))
        tap(text(R.string.passwords))
        assertShown(text(R.string.passwords_what))
        tap(text(R.string.grant_receive_passwords))
        assertShown(text(R.string.confirm_receive_passwords, "Test PC"))
        tap(text(R.string.action_cancel))
        assertEquals(before, grants())
        tap(text(R.string.grant_send_passwords))
        assertShown(text(R.string.confirm_send_passwords, "Test PC"))
        assertEquals(before, grants())
        tap(text(R.string.action_cancel))
        tap(text(R.string.grant_receive_passwords))
        tap(text(R.string.action_turn_on))
        awaitGrants("receiving passwords") { it == before.copy(receiveSensitive = true) }
        assertShown(text(R.string.passwords_receiving))

        // The other device only offers it once it has heard that we take it.
        val secret = "secret ${System.nanoTime()}"
        val arrived = async(start = CoroutineStart.UNDISPATCHED) {
            checkNotNull(NodeRunner.node).events.filterIsInstance<NodeEvent.RemoteClipReceived>().first()
        }
        kotlinx.coroutines.delay(1_000)
        other.send(secret, Sensitivity.SENSITIVE)
        assertEquals(true, withTimeout(WAIT) { arrived.await() }.clip.content.let { it is Content.Text && it.text == secret })

        // Off again needs no question.
        tap(text(R.string.grant_receive_passwords))
        awaitGrants("off again") { it == before }
    }

    @Test
    fun removalByTheOtherDeviceIsSaidUntilDismissed() = runBlocking {
        open()
        tap("Test PC")
        other.unpair(checkNotNull(NodeRunner.node).identity().deviceId)
        await("removed") { NodeRunner.peers.value.isEmpty() }
        // The device page has closed, and the main one says why.
        val line = text(R.string.removed_by, "Test PC")
        assertShown(line)
        await("the page gone") { !shown(text(R.string.remove_device)) }
        closeApp()
        open()
        assertShown(line)
        tap(text(R.string.action_dismiss))
        await("dismissed") { Removals.lines.value.isEmpty() }
        assertFalse(shown(line))
    }

    @Test
    fun aRemovalWithTheAppClosedIsSaved() = runBlocking {
        other.unpair(checkNotNull(NodeRunner.node).identity().deviceId)
        await("removed") { NodeRunner.peers.value.isEmpty() && Removals.lines.value.isNotEmpty() }
        val saved = preferences(context).getStringSet("removed_by", null).orEmpty()
        assertEquals(1, saved.size)
        open()
        assertShown(text(R.string.removed_by, "Test PC"))
        tap(text(R.string.action_dismiss))
        assertEquals(emptySet<String>(), preferences(context).getStringSet("removed_by", null))
    }

    @Test
    fun aDeviceRemovedHereClosesItsPage() = runBlocking {
        open()
        tap("Test PC")
        tap(text(R.string.remove_device))
        tap(text(R.string.action_remove))
        await("removed") { NodeRunner.peers.value.isEmpty() }
        assertShown(text(R.string.add_device))
        assertFalse(shown(text(R.string.removed_by, "Test PC")))
    }

    @Test
    fun withSyncOffThePageCanBeReadButNotChanged() = runBlocking {
        saveSyncWanted(context, false)
        request(false)
        assertStopped()
        open()
        tap("Test PC")
        assertShown(text(R.string.change_needs_sync))
        assertShown(text(R.string.peer_offline))
        assertFalse(enabled(text(R.string.send_never)))
        assertFalse(enabled(text(R.string.remove_device)))
        back()
        menu(R.string.diagnostics)
        assertShown(text(R.string.why_off))
    }

    @Test
    fun diagnosticsWithoutWifi() = runBlocking {
        shell("cmd wifi set-wifi-enabled disabled")
        await("no Wi-Fi") { SyncService.state.value == SyncState.NoWifi }
        open()
        menu(R.string.diagnostics)
        assertShown(text(R.string.why_no_wifi))
    }

    @Test
    fun diagnosticsWithoutDevices() = runBlocking {
        onMain { NodeRunner.unpair(other.id) }
        await("no peers") { NodeRunner.peers.value.isEmpty() }
        open()
        menu(R.string.diagnostics)
        assertShown(text(R.string.why_no_devices))
        assertShown(text(R.string.this_device))
    }

    @Test
    fun theAutomaticPageWarnsAboutPasswordsAndTakesThePermissionBack() = runBlocking {
        open()
        menu(R.string.advanced)
        tap(text(R.string.auto))
        assertShown(text(R.string.auto_passwords))
        assertShown("adb shell pm revoke ${context.packageName} android.permission.READ_LOGS")
        back()
        assertShown(text(R.string.advanced))
    }

    @Test
    fun automaticSendingIsOnTheMainPageOnlyWhileItIsOn() = runBlocking {
        open()
        // The row below it: both would be on the screen.
        assertShown(text(R.string.clip_previews))
        assertFalse("shown while off", shown(text(R.string.auto)))
        try {
            onMain { AutoMode.setEnabled(context, true) }
            assertShown(text(R.string.auto))
        } finally {
            onMain { AutoMode.setEnabled(context, false) }
        }
    }
}

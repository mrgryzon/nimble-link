// SPDX-License-Identifier: GPL-3.0-or-later
package io.github.mrgryzon.nibble

import android.Manifest
import android.app.Activity
import android.app.UiAutomation
import android.graphics.Bitmap
import android.view.KeyEvent
import android.view.WindowManager
import androidx.test.platform.app.InstrumentationRegistry
import io.github.mrgryzon.nibble.core.ffi.FileAccess
import io.github.mrgryzon.nibble.core.ffi.PeerGrantsChange
import io.github.mrgryzon.nibble.core.ffi.PeerState
import io.github.mrgryzon.nibble.core.ffi.PairingUpdate
import io.github.mrgryzon.nibble.core.ffi.ReceiveMode
import java.io.File
import kotlin.time.Duration.Companion.seconds
import kotlinx.coroutines.delay
import kotlinx.coroutines.runBlocking
import org.junit.Assume.assumeTrue
import org.junit.Test

private const val LONG_NAME = "Alexandra’s very long work laptop in the upstairs study"

/**
 * Not a test: pictures of the pages for a person to look at, in the app's `files/ui`. Only with
 * `-e screenshots true`, because it changes the system's theme, font scale and rotation.
 */
class ScreenshotTest {
    private val directory = File(context.filesDir, "ui")

    private suspend fun shot(name: String) {
        idle()
        delay(700)
        val bitmap = instrumentation.uiAutomation.takeScreenshot()
        File(directory, "$name.png").outputStream().use {
            bitmap.compress(Bitmap.CompressFormat.PNG, 100, it)
        }
    }

    /** The page from its top to its end. */
    private suspend fun page(name: String) {
        while (scroll(forward = false)) delay(200)
        shot(name)
        var part = 2
        while (part < 8 && scroll()) shot("$name-${part++}")
        while (scroll(forward = false)) delay(200)
    }

    private fun back() {
        instrumentation.sendKeyDownUpSync(KeyEvent.KEYCODE_BACK)
        idle()
    }

    /** "Where to sync": as installed, then chosen networks with the name in the list and without. */
    private suspend fun where(mode: String) {
        tap(text(R.string.where))
        page("$mode-where")
        onMain { saveWhereToSync(context, Where.FOUND) }
        await("silent") { SyncService.state.value is SyncState.Silent }
        back()
        page("$mode-main-silent")
        onMain {
            saveChosenNetworks(context, setOf("\"AndroidWifi\"", "\"Office guests\""))
            saveWhereToSync(context, Where.CHOSEN)
        }
        // The main page changes with the state: a button read meanwhile may be gone at once.
        idle()
        delay(2_000)
        tap(text(R.string.where))
        page("$mode-where-chosen")
        back()
        onMain { saveWhereToSync(context, Where.EVERY) }
        await("running again") { SyncService.state.value is SyncState.Running }
    }

    /** "Where to sync" once more, with the location access that could not be taken back. */
    private suspend fun allowedLocation() {
        for (permission in listOf(
            Manifest.permission.ACCESS_COARSE_LOCATION,
            Manifest.permission.ACCESS_FINE_LOCATION,
            Manifest.permission.ACCESS_BACKGROUND_LOCATION,
        )) {
            instrumentation.uiAutomation.grantRuntimePermission(context.packageName, permission)
        }
        for ((mode, night, scale) in listOf(
            Triple("light", "no", "1.0"),
            Triple("dark", "yes", "1.0"),
            Triple("large", "no", "2.0"),
        )) {
            shell("cmd uimode night $night")
            shell("settings put system font_scale $scale")
            idle()
            delay(2_000)
            val activity = openMain()
            where("allowed-$mode")
            onMain { activity.finish() }
            await("the window gone") { activity.isDestroyed }
        }
        shell("cmd uimode night no")
        shell("settings put system font_scale 1.0")
    }

    private fun me() = checkNotNull(NodeRunner.node).identity().deviceId

    private suspend fun open(): Activity {
        // A window opened while a new theme, font or rotation is taken up is replaced at once.
        idle()
        delay(2_000)
        return openMain()
    }

    private suspend fun close(activity: Activity) {
        onMain { activity.finish() }
        await("the window gone") { activity.isDestroyed }
    }

    private suspend fun connected(other: OtherDevice) = await("connected") {
        NodeRunner.peers.value.any { it.id == other.id && it.state == PeerState.CONNECTED } &&
            other.peers.value.any { it.state == PeerState.CONNECTED }
    }

    /** A file that waits for its answer, on the main page and on the device's. */
    private suspend fun arriving(mode: String, other: OtherDevice) {
        onMain { NodeRunner.changeGrants(other.id, PeerGrantsChange(files = FileAccess.ASK)) }
        await("asks") { NodeRunner.peers.value.single().files == FileAccess.ASK }
        other.sendFiles(me(), MadeUp("holiday.jpg", 5 shl 19))
        await("the offer") { NodeRunner.transfers.value.isNotEmpty() }
        shot("$mode-main-arriving")
        tap(text(R.string.action_decline))
        await("declined") { NodeRunner.transfers.value.isEmpty() }
        onMain { NodeRunner.dismissOutcome() }
    }

    private suspend fun settings(mode: String, other: OtherDevice) {
        for ((row, name) in listOf(
            R.string.received_files to "received",
            R.string.shared_folders to "shared",
        )) {
            tap(text(row))
            page("$mode-$name")
            back()
        }
        tapDescribed(text(R.string.menu))
        shot("$mode-menu")
        tap(text(R.string.diagnostics))
        page("$mode-diagnostics")
        back()
        menu(R.string.advanced)
        page("$mode-advanced")
        tap(text(R.string.auto))
        page("$mode-auto")
        back()
        back()
        menu(R.string.about)
        page("$mode-about")
        back()

        val folder = File(context.cacheDir, "screenshot-share")
        File(folder, "Beach").mkdirs()
        File(folder, "boat.jpg").writeText("x".repeat(20_000))
        File(folder, "notes of the whole summer, final version.txt").writeText("x")
        other.share(folder)
        other.mayBrowse(me(), true)
        await("may look") { NodeRunner.peers.value.single().mayBrowse == true }
        tap(LONG_NAME)
        tap(text(R.string.browse))
        tap("screenshot-share")
        tap("boat.jpg")
        shot("$mode-browse")
        // Out of the folder, the browser and the device's page, however many steps that takes.
        repeat(5) {
            if (!shown(text(R.string.sync))) {
                back()
                delay(1_000)
            }
        }
        assertShown(text(R.string.sync))
        other.unshareAll()
        folder.deleteRecursively()
    }

    private suspend fun addPages(mode: String) {
        val activity = open()
        tap(text(R.string.add_device))
        page("$mode-add")
        for ((way, name) in listOf(R.string.pair_scan to "scan", R.string.pair_paste to "paste")) {
            tap(text(way))
            insecure(activity)
            shot("$mode-$name")
            back()
        }
        close(activity)
    }

    private suspend fun device(mode: String) {
        tap(LONG_NAME)
        page("$mode-device")
        tap(text(R.string.passwords))
        tap(text(R.string.details))
        page("$mode-device-open")
        tap(text(R.string.grant_send_passwords))
        shot("$mode-confirm")
        tap(text(R.string.action_cancel))
        back()
    }

    private suspend fun pages(mode: String, other: OtherDevice) {
        connected(other)
        addPages(mode)
        var activity = open()
        page("$mode-main-linked")
        onMain { Removals.add(context, "gone", LONG_NAME) }
        shot("$mode-main-removed")
        onMain { Removals.dismiss(context, "gone") }
        device(mode)
        arriving(mode, other)
        settings(mode, other)
        where(mode)

        other.stop()
        await("offline") { NodeRunner.peers.value.none { it.state == PeerState.CONNECTED } }
        page("$mode-main-waiting")
        tap(LONG_NAME)
        page("$mode-device-offline")
        back()
        saveSyncWanted(context, false)
        request(false)
        assertStopped()
        close(activity)
        activity = open()
        page("$mode-main-off")
        close(activity)
        saveSyncWanted(context, true)
        request(true)
        assertRunning()
        onMain { NodeRunner.unpair(other.id) }
        await("no peers") { NodeRunner.peers.value.isEmpty() }
        activity = open()
        page("$mode-main-empty")
        close(activity)
        other.open()
        other.unpair(me())
        pairWith(other)
    }

    /** Only the main page and the device's, for a large font and on the side. */
    private suspend fun mainAndDevice(mode: String) {
        val activity = open()
        page("$mode-main")
        device(mode)
        close(activity)
    }

    /** Pictures are black with FLAG_SECURE; only a test in the app's process can lift it. */
    private suspend fun insecure(activity: Activity) {
        idle()
        delay(300)
        onMain { activity.window.clearFlags(WindowManager.LayoutParams.FLAG_SECURE) }
    }

    /** "Show 8-digit code" and "Enter code", with what can be said on them. */
    private suspend fun codePages(mode: String, other: OtherDevice, client: Client) {
        idle()
        delay(2_000)
        val network = awaitWifi()
        val activity = openMain()
        addDevice(R.string.pair_show)
        await("the link") { NodeRunner.pairing.value is PairingState.Window }
        insecure(activity)
        page("$mode-qr")
        tap(text(R.string.action_show_digits))
        await("the code") { NodeRunner.pairing.value is PairingState.CodeWindow }
        insecure(activity)
        page("$mode-code")
        repeat(3) { attempt ->
            val window = NodeRunner.pairing.value as PairingState.CodeWindow
            val wrong = window.code.replaceFirstChar { (((it - '0') + 1) % 10).toString() }
            other.enter(wrong, window.address!!)
            other.next<PairingUpdate.InitiatorFailed>()
            await("answered") { NodeRunner.pairing.value !== window }
            if (attempt == 0) {
                await("a new code") { NodeRunner.pairing.value is PairingState.CodeWindow }
                insecure(activity)
                page("$mode-code-renewed")
            }
        }
        await("locked") { NodeRunner.pairing.value is PairingState.Locked }
        insecure(activity)
        page("$mode-code-locked")
        back()
        // "Add device" has to be there, or its title is taken for the button of the main page.
        find(text(R.string.pair_enter))

        val shown = other.openCode()
        addDevice(R.string.pair_enter)
        insecure(activity)
        page("$mode-enter-empty")
        val advertisement = checkNotNull(other.codeAdvertisement)
        // Two of one name, one of them very long: the addresses tell them apart.
        for ((instance, port) in listOf(advertisement.instance to other.port, "abcdefghijklmnop" to 9)) {
            client.register(
                network,
                instance,
                port,
                type = "_nibble-pair._udp",
                attributes = advertisement.txt.mapValues { it.value.decodeToString() },
            )
        }
        // Not "== 2": the system may still remember an announcement of an earlier run.
        await("found") { NodeRunner.found.value.size >= 2 }
        page("$mode-enter-list")
        while (scroll(forward = false)) delay(200)
        tap(text(R.string.enter_by_address))
        enter(0, "$WIFI_ADDRESS:${other.port}")
        val wrong = shown.code.replaceFirstChar { (((it - '0') + 1) % 10).toString() }
        enter(1, wrong)
        page("$mode-enter-typing")
        tap(text(R.string.action_pair))
        await("refused") { NodeRunner.pairing.value.entryError != null }
        insecure(activity)
        page("$mode-enter-wrong")
        other.cancel()
        onMain { client.unregisterAll() }
        back()
        onMain { activity.finish() }
        await("the window gone") { activity.isDestroyed }
    }

    /** Only the pages of the 8-digit code: light, dark, large font. */
    @Test
    fun codeScreenshots() = runBlocking {
        assumeTrue(InstrumentationRegistry.getArguments().getString("screenshots") == "true")
        requireLocalNetwork()
        check(directory.isDirectory || directory.mkdirs())
        val wanted = syncWanted(context)
        val client = Client()
        try {
            for ((mode, night, scale) in listOf(
                Triple("light", "no", "1.0"),
                Triple("dark", "yes", "1.0"),
                Triple("large", "no", "2.0"),
            )) {
                shell("cmd uimode night $night")
                shell("settings put system font_scale $scale")
                // The lockout is kept by the core: a new process of it for each round.
                saveSyncWanted(context, true)
                request(true)
                assertRunning()
                val other = OtherDevice.start(bind = WIFI_ADDRESS, name = LONG_NAME)
                try {
                    codePages(mode, other, client)
                } finally {
                    other.close()
                    onMain { NodeRunner.dismissPairing() }
                    request(false)
                    assertStopped()
                }
            }
        } finally {
            onMain { client.close() }
            shell("cmd uimode night no")
            shell("settings put system font_scale 1.0")
            saveSyncWanted(context, wanted)
        }
    }

    /** The pictures of the README (`docs/screenshots/`): tidy status bar, no setup, short names. */
    private suspend fun readme(mode: String, other: OtherDevice) {
        connected(other)
        val activity = open()
        while (until(1.seconds) { shown(text(R.string.action_not_now)) }) {
            tap(text(R.string.action_not_now))
            delay(1_000)
        }
        shot("readme-main-$mode")
        tap("Desktop")
        shot("readme-device-$mode")
        back()
        onMain { NodeRunner.changeGrants(other.id, PeerGrantsChange(receive = ReceiveMode.ASK)) }
        await("asks") { NodeRunner.peers.value.single().grants.receive == ReceiveMode.ASK }
        other.send("The train leaves at 14:20 from platform 3.")
        await("waits") { NodeRunner.waiting.value.isNotEmpty() }
        shell("cmd notification set_dnd priority")
        delay(6_000)
        shot("readme-waiting-$mode")
        tap(text(R.string.action_discard))
        await("gone") { NodeRunner.waiting.value.isEmpty() }
        onMain { NodeRunner.changeGrants(other.id, PeerGrantsChange(receive = ReceiveMode.AUTO)) }
        close(activity)
    }

    @Test
    fun readmeScreenshots() = runBlocking {
        assumeTrue(InstrumentationRegistry.getArguments().getString("screenshots") == "true")
        requireLocalNetwork()
        check(directory.isDirectory || directory.mkdirs())
        val wanted = syncWanted(context)
        saveSyncWanted(context, true)
        request(true)
        assertRunning()
        val other = OtherDevice.start(name = "Desktop")
        val demo = "am broadcast -a com.android.systemui.demo -e command"
        shell("settings put global sysui_demo_allowed 1")
        try {
            shell("$demo clock -e hhmm 1000")
            shell("$demo notifications -e visible false")
            shell("$demo battery -e level 100 -e plugged false")
            pairWith(other)
            other.share(File(context.cacheDir, "Photos").apply { mkdirs() })
            other.mayBrowse(me(), true)
            await("may look") { NodeRunner.peers.value.single().mayBrowse == true }
            for ((mode, night) in listOf("light" to "no", "dark" to "yes")) {
                shell("cmd uimode night $night")
                readme(mode, other)
            }
        } finally {
            shell("$demo exit")
            shell("settings delete global sysui_demo_allowed")
            shell("cmd notification set_dnd off")
            shell("cmd uimode night no")
            other.close()
            onMain { NodeRunner.peers.value.forEach { NodeRunner.unpair(it.id) } }
            await("no peers") { NodeRunner.peers.value.isEmpty() }
            saveSyncWanted(context, wanted)
            request(false)
            assertStopped()
        }
    }

    @Test
    fun screenshots() = runBlocking {
        assumeTrue(InstrumentationRegistry.getArguments().getString("screenshots") == "true")
        requireLocalNetwork()
        directory.deleteRecursively()
        check(directory.mkdirs())
        val wanted = syncWanted(context)
        saveSyncWanted(context, true)
        request(true)
        assertRunning()
        val other = OtherDevice.start(name = LONG_NAME)
        try {
            pairWith(other)
            shell("cmd uimode night no")
            pages("light", other)
            shell("cmd uimode night yes")
            pages("dark", other)
            shell("cmd uimode night no")
            shell("settings put system font_scale 2.0")
            mainAndDevice("large")
            addPages("large")
            shell("settings put system font_scale 1.0")
            instrumentation.uiAutomation.setRotation(UiAutomation.ROTATION_FREEZE_90)
            mainAndDevice("landscape")
            instrumentation.uiAutomation.setRotation(UiAutomation.ROTATION_FREEZE_0)
            allowedLocation()
        } finally {
            instrumentation.uiAutomation.setRotation(UiAutomation.ROTATION_FREEZE_0)
            instrumentation.uiAutomation.setRotation(UiAutomation.ROTATION_UNFREEZE)
            shell("cmd uimode night no")
            shell("settings put system font_scale 1.0")
            other.close()
            onMain { NodeRunner.peers.value.forEach { NodeRunner.unpair(it.id) } }
            await("no peers") { NodeRunner.peers.value.isEmpty() }
            saveSyncWanted(context, wanted)
            request(false)
            assertStopped()
        }
    }
}

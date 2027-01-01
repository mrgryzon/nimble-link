// SPDX-License-Identifier: GPL-3.0-or-later
package io.github.mrgryzon.nibble

import android.app.Activity
import android.content.ClipData
import android.content.ClipDescription
import android.content.ClipboardManager
import android.content.Intent
import android.os.SystemClock
import io.github.mrgryzon.nibble.core.ffi.PeerGrants
import io.github.mrgryzon.nibble.core.ffi.PeerState
import io.github.mrgryzon.nibble.core.ffi.ReceiveMode
import io.github.mrgryzon.nibble.core.ffi.SendMode
import io.github.mrgryzon.nibble.core.ffi.Sensitivity
import java.io.File
import java.util.UUID
import kotlin.time.Duration
import kotlin.time.Duration.Companion.seconds
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.delay
import kotlinx.coroutines.runBlocking
import kotlinx.coroutines.withContext
import kotlinx.coroutines.withTimeoutOrNull
import org.junit.After
import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertNotNull
import org.junit.Assert.assertNull
import org.junit.Assert.assertTrue
import org.junit.Before
import org.junit.Test

/** A received item stays this long if it is sensitive (docs/protocol/05 §5.8), and some more. */
private val TTL_PASSED = 45.seconds

internal fun clipboard() = context.getSystemService(ClipboardManager::class.java)

internal suspend fun <T> onMain(block: () -> T): T = withContext(Dispatchers.Main) { block() }

/**
 * What is on the clipboard. Only a focused app may read it, or the shell, whose permission is
 * borrowed here. On the main thread, so that the app's own code never runs with it.
 */
internal suspend fun readClipboard(): ClipData? = onMain {
    val automation = instrumentation.uiAutomation
    automation.adoptShellPermissionIdentity("android.permission.READ_CLIPBOARD_IN_BACKGROUND")
    try {
        clipboard().primaryClip
    } finally {
        automation.dropShellPermissionIdentity()
    }
}

internal suspend fun text(): String? = readClipboard()?.getItemAt(0)?.text?.toString()

internal suspend fun copy(text: String) =
    onMain { clipboard().setPrimaryClip(ClipData.newPlainText("test", text)) }

internal suspend fun until(timeout: Duration, condition: suspend () -> Boolean): Boolean =
    withTimeoutOrNull(timeout) {
        while (!condition()) delay(50)
        true
    } ?: false

internal suspend fun awaitText(expected: String) {
    // No text in the message: it may be huge.
    assertTrue("the clip did not arrive", until(20.seconds) { text() == expected })
}

/** Received clips on the clipboard. The app has no window unless a test opens one. */
class ClipboardTest {
    private var wanted = true
    private var activity: Activity? = null
    private lateinit var other: OtherDevice

    @Before
    fun setUp() = runBlocking {
        requireLocalNetwork()
        wanted = syncWanted(context)
        assertStopped()
        shell("input keyevent KEYCODE_WAKEUP")
        shell("wm dismiss-keyguard")
        request(true)
        assertRunning()
        other = OtherDevice.start()
        onMain { NodeRunner.openPairingWindow() }
        await("our code") { NodeRunner.pairing.value is PairingState.Window }
        other.pair((NodeRunner.pairing.value as PairingState.Window).link)
        await("connected") {
            NodeRunner.peers.value.any { it.id == other.id && it.state == PeerState.CONNECTED } &&
                other.peers.value.any { it.state == PeerState.CONNECTED }
        }
        onMain { NodeRunner.dismissPairing() }
        copy("before")
    }

    @After
    fun tearDown() = runBlocking {
        // Also runs when setUp was skipped.
        if (!::other.isInitialized) return@runBlocking
        activity?.let { opened ->
            onMain { opened.finish() }
            await("the window gone") { opened.isDestroyed }
        }
        other.close()
        request(true)
        assertRunning()
        onMain { NodeRunner.peers.value.forEach { NodeRunner.unpair(it.id) } }
        await("no peers") { NodeRunner.peers.value.isEmpty() }
        saveSyncWanted(context, wanted)
        request(false)
        assertStopped()
        onMain { clipboard().clearPrimaryClip() }
        ImageFiles.of(context).keepOnly(null)
    }

    private suspend fun openApp() {
        val intent = Intent(context, MainActivity::class.java).addFlags(Intent.FLAG_ACTIVITY_NEW_TASK)
        val opened = instrumentation.startActivitySync(intent)
        activity = opened
        await("window focus") { opened.hasWindowFocus() }
    }

    private suspend fun assertArrives(text: String): ClipDescription {
        other.send(text)
        awaitText(text)
        return checkNotNull(readClipboard()).description
    }

    @Test
    fun arrivesUnchangedInTheBackground() = runBlocking {
        // The app itself cannot look: nothing of it is on the screen.
        assertNull(onMain { clipboard().primaryClip })
        val large = "0123456789 abcdefghij\n".repeat(5_000)
        assertTrue(large.length > 100_000)
        for (text in listOf(" a leading space, 👍🏽 and\ttwo\r\nlines\n", large)) {
            val description = assertArrives(text)
            assertEquals("Nibble Link", description.label.toString())
            val extras = checkNotNull(description.extras)
            assertTrue(extras.getBoolean(ClipDescription.EXTRA_IS_REMOTE_DEVICE))
            assertFalse(extras.containsKey(ClipDescription.EXTRA_IS_SENSITIVE))
            val marker = extras.getString("${context.packageName}.item").orEmpty()
            assertTrue(marker, Regex("${other.id}\\.\\d+").matches(marker))
        }
    }

    private suspend fun awaitImage(mime: String = "image/png") {
        assertTrue(
            "the image did not arrive",
            until(20.seconds) { readClipboard()?.description?.getMimeType(0) == mime },
        )
    }

    /** A PNG of its own for each call, ending in [text]. */
    private fun picture(text: String = UUID.randomUUID().toString()) = bytes("png") + text.toByteArray()

    private suspend fun assertOnClipboard(data: ByteArray) = assertTrue(
        "the image did not arrive",
        until(20.seconds) {
            val uri = readClipboard()?.getItemAt(0)?.uri ?: return@until false
            clipFiles().singleOrNull()?.let { File(context.cacheDir, "clips/$it") }
                ?.readBytes()?.contentEquals(data) == true && uri.lastPathSegment == clipFiles().single()
        },
    )

    @Test
    fun anotherAppPastesAReceivedImage() = runBlocking {
        val secret = "IMAGE-SECRET-${UUID.randomUUID()}"
        val first = picture(secret)
        other.send(png(first))
        assertOnClipboard(first)
        val description = checkNotNull(readClipboard()).description
        assertEquals("image/png", description.getMimeType(0))
        val extras = checkNotNull(description.extras)
        assertTrue(extras.getBoolean(ClipDescription.EXTRA_IS_REMOTE_DEVICE))
        assertFalse(extras.containsKey(ClipDescription.EXTRA_IS_SENSITIVE))
        val marker = extras.getString("${context.packageName}.item").orEmpty()
        assertEquals("$marker.png", clipFiles().single())
        // With nothing of ours on the screen.
        assertPastes(first)
        openApp()
        val second = picture()
        other.send(png(second))
        assertOnClipboard(second)
        assertPastes(second)
        assertFalse("content in the log", secret in shell("logcat -d"))
    }

    @Test
    fun onlyTheFileOfTheImageOnTheClipboardStays() = runBlocking {
        repeat(5) { other.send(png(picture("quickly $it"))) }
        assertOnClipboard(picture("quickly 4"))
        assertArrives("text after an image")
        assertTrue("files left: ${clipFiles()}", until(5.seconds) { clipFiles().isEmpty() })
        val image = picture()
        other.send(png(image))
        assertOnClipboard(image)
        // And what a start of the service finds.
        val dir = File(context.cacheDir, "clips")
        File(dir, "old.1.png").apply { writeText("old") }.setLastModified(1_000)
        File(dir, "gone.2.secret.png").writeText("secret")
        File(dir, "half.3.png.tmp").writeText("half")
        ImageFiles.of(context).cleanAtStart()
        assertEquals(1, clipFiles().size)
        assertPastes(image)
    }

    @Test
    fun aSensitiveImageLosesItsFileOnTimeAndItsClipWhenTheAppIsOpened() = runBlocking {
        receivePassword()
        val image = picture()
        other.send(png(image), Sensitivity.SENSITIVE)
        awaitImage()
        val extras = checkNotNull(readClipboard()?.description?.extras)
        assertTrue(extras.getBoolean(ClipDescription.EXTRA_IS_SENSITIVE))
        assertTrue(clipFiles().single().endsWith(".secret.png"))
        assertPastes(image)
        awaitDue()
        assertEquals(emptyList<String>(), clipFiles())
        assertNotNull(readClipboard())
        openApp()
        assertTrue("not cleared", until(5.seconds) { readClipboard() == null })
    }

    @Test
    fun anImageOfTheLargestSizeArrives() = runBlocking {
        val data = bytes("max")
        val before = Peak.reset()
        val start = SystemClock.elapsedRealtime()
        other.send(png(data))
        awaitImage()
        measured(
            "in: ${data.size} bytes from the other node to the clipboard in " +
                "${SystemClock.elapsedRealtime() - start} ms, resident $before -> ${Peak.read()} MB " +
                "(both nodes and the test's copy in one process)",
        )
        assertPastes(data)
        assertArrives("after the large one")
        Unit
    }

    @Test
    fun theLastOfSeveralStays() = runBlocking {
        for (number in 1..5) other.send("quickly $number")
        awaitText("quickly 5")
        delay(1.seconds)
        assertEquals("quickly 5", text())
    }

    /** Sends a password once both sides allow it; it takes a moment until the other knows. */
    private suspend fun receivePassword(): String {
        val all = PeerGrants(SendMode.AUTO, ReceiveMode.AUTO, sendSensitive = true, receiveSensitive = true)
        val us = assertRunning()
        val id = us.identity().deviceId
        onMain { us.setPeerGrants(other.id, all) }
        other.setPeerGrants(id, all)
        await("the grants") {
            other.peers.value.any { it.id == id && it.grants.sendSensitive }
        }
        repeat(20) { attempt ->
            val password = "password $attempt ${UUID.randomUUID()}"
            other.send(password, Sensitivity.SENSITIVE)
            if (until(1.seconds) { text() == password }) return password
        }
        throw AssertionError("no sensitive clip arrived")
    }

    private suspend fun awaitDue() {
        assertTrue("no clear asked for", until(TTL_PASSED) { onMain { NodeRunner.clearDue != null } })
    }

    @Test
    fun aPasswordIsClearedWhenTheAppIsOpened() = runBlocking {
        val password = receivePassword()
        val extras = checkNotNull(readClipboard()?.description?.extras)
        assertTrue(extras.getBoolean(ClipDescription.EXTRA_IS_SENSITIVE))
        awaitDue()
        assertEquals(password, text())
        openApp()
        assertTrue("not cleared", until(5.seconds) { readClipboard() == null })
        assertNull(onMain { NodeRunner.clearDue })
    }

    /** The core counts the time of the newest item only, and that one was not written. */
    @Test
    fun aPasswordIsDueWhenANewerItemIsTooLarge() = runBlocking {
        receivePassword()
        other.send("x".repeat(1_047_000))
        assertTrue("not due", until(10.seconds) { onMain { NodeRunner.clearDue != null } })
        openApp()
        assertTrue("not cleared", until(5.seconds) { readClipboard() == null })
    }

    @Test
    fun somethingCopiedSinceStays() = runBlocking {
        receivePassword()
        awaitDue()
        copy("my own")
        openApp()
        assertTrue("still due", until(5.seconds) { onMain { NodeRunner.clearDue == null } })
        assertEquals("my own", text())
    }

    @Test
    fun aPasswordIsClearedAtOnceWhileTheAppIsOpen() = runBlocking {
        openApp()
        receivePassword()
        assertNotNull(readClipboard())
        assertTrue("not cleared", until(TTL_PASSED) { readClipboard() == null })
        assertNull(onMain { NodeRunner.clearDue })
    }

    @Test
    fun aTooLargeTextIsLeftOut() = runBlocking {
        val secret = "TOO-LARGE-${UUID.randomUUID()}"
        // More than Binder takes, less than the core sends (1 MiB), and a length of its own, so
        // that the line of an earlier run does not count.
        val size = 1_047_000 + (System.nanoTime() % 1_000).toInt()
        other.send(secret.padEnd(size, 'x'))
        assertTrue(
            "no log line",
            until(20.seconds) { "($size bytes): " in shell("logcat -d -s NibbleClip") },
        )
        assertEquals("before", text())
        assertFalse("text in the log", secret in shell("logcat -d"))
        assertArrives("after the large one")
        Unit
    }

    @Test
    fun nothingIsWrittenAfterTurnOff() = runBlocking {
        val turnOff = Intent(context, SyncService::class.java)
            .setAction("io.github.mrgryzon.nibble.TURN_OFF")
        onMain { context.startService(turnOff) }
        assertStopped()
        other.send("too late")
        delay(3.seconds)
        assertEquals("before", text())
    }
}

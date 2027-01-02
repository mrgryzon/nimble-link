// SPDX-License-Identifier: GPL-3.0-or-later
package io.github.mrgryzon.nibble

import android.app.Activity
import android.content.Intent
import android.os.Build
import android.os.Process
import io.github.mrgryzon.nibble.core.ffi.ImageFormat
import java.util.UUID
import kotlin.time.Duration.Companion.seconds
import kotlinx.coroutines.delay
import kotlinx.coroutines.runBlocking
import kotlinx.coroutines.withTimeout
import org.junit.After
import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertTrue
import org.junit.Assume.assumeTrue
import org.junit.Before
import org.junit.Test

private fun fresh() = "auto ${UUID.randomUUID()}"

private const val COPIER = "io.github.mrgryzon.nibble.test/io.github.mrgryzon.nibble.helper.CopyActivity"

/**
 * Automatic sending, with a copy made by another app. It needs READ_LOGS, which cannot be given
 * from here: granting it kills the app. So before the run, or these tests are skipped:
 * `adb shell pm grant io.github.mrgryzon.nibble android.permission.READ_LOGS`
 */
class AutoSendTest {
    private var wanted = true
    private var activity: Activity? = null
    private var other: OtherDevice? = null
    private val peer get() = checkNotNull(other)

    @Before
    fun setUp() = runBlocking {
        assumeTrue("needs READ_LOGS (see the class)", readLogsGranted(context))
        requireLocalNetwork()
        wanted = syncWanted(context)
        assertStopped()
        overlay(true)
        shell("input keyevent KEYCODE_WAKEUP")
        shell("wm dismiss-keyguard")
        onMain {
            AutoMode.setEnabled(context, false)
            preferences(context).edit().remove("auto_tested").commit()
            clipboard().clearPrimaryClip()
        }
        saveSyncWanted(context, true)
        request(true)
        assertRunning()
        other = OtherDevice.start()
        pairWith(peer)
    }

    @After
    fun tearDown() = runBlocking {
        val device = other ?: return@runBlocking
        closeApp()
        onMain {
            AutoMode.endTest(context)
            AutoMode.setEnabled(context, false)
            preferences(context).edit().remove("auto_tested").commit()
        }
        overlay(false)
        device.close()
        request(true)
        assertRunning()
        onMain { NodeRunner.peers.value.forEach { NodeRunner.unpair(it.id) } }
        await("no peers") { NodeRunner.peers.value.isEmpty() }
        saveSyncWanted(context, wanted)
        request(false)
        assertStopped()
        onMain { clipboard().clearPrimaryClip() }
    }

    private fun overlay(allowed: Boolean) {
        shell("appops set ${context.packageName} SYSTEM_ALERT_WINDOW ${if (allowed) "allow" else "deny"}")
    }

    private suspend fun openApp() {
        activity = openMain()
    }

    /** The window that was left, with the page it showed. */
    private suspend fun backToApp() {
        val opened = checkNotNull(activity)
        context.startActivity(
            Intent(context, MainActivity::class.java)
                .addFlags(Intent.FLAG_ACTIVITY_NEW_TASK or Intent.FLAG_ACTIVITY_SINGLE_TOP),
        )
        await("window focus") { opened.hasWindowFocus() }
        idle()
    }

    private suspend fun closeApp() {
        val opened = activity ?: return
        activity = null
        onMain { opened.finish() }
        await("the app closed") { opened.isDestroyed }
    }

    /** The system's question, if it asks; under instrumentation it may not. */
    private suspend fun allowLogs(until: () -> Boolean) {
        withTimeout(20.seconds) {
            while (!onMain(until)) {
                if (shown("Allow one-time access")) tap("Allow one-time access")
                delay(100)
            }
        }
    }

    /** Switched on as after a passed test, started from the app, which is then left. */
    private suspend fun switchedOn() {
        onMain {
            preferences(context).edit().putString("auto_tested", Build.FINGERPRINT).commit()
            AutoMode.setEnabled(context, true)
        }
        openApp()
        allowLogs { AutoMode.state.value == AutoState.ACTIVE }
        closeApp()
        leaveApp()
    }

    private fun leaveApp() {
        shell("input keyevent KEYCODE_HOME")
        idle()
    }

    private suspend fun copyElsewhere(text: String, sensitive: Boolean = false) {
        // The debounce of an earlier copy.
        delay(1.seconds)
        val extra = if (sensitive) " --ez sensitive true" else ""
        // No spaces: the shell would not quote them.
        shell("am start -W -n $COPIER --es text ${text.replace(' ', '_')}$extra")
    }

    private fun sent(text: String) = text.replace(' ', '_')

    private suspend fun assertReceived(text: String) {
        val got = withTimeout(WAIT) { peer.received.receive() }
        assertTrue("another text arrived", got == sent(text))
    }

    private suspend fun assertNothingSent() {
        delay(3.seconds)
        assertTrue("something was sent", peer.received.tryReceive().isFailure)
    }

    private suspend fun awaitNoWindow() {
        await("no window left") { AutoReadActivity.count == 0 }
    }

    @Test
    fun theTestThenACopyInAnotherAppArrives() = runBlocking {
        openApp()
        menu(R.string.advanced)
        tap(text(R.string.auto))
        assertFalse(enabled(text(R.string.auto_send)))
        tap(text(R.string.auto_test))
        allowLogs { AutoMode.running }
        delay(3.seconds)
        // To the other app: our window would send the clip itself when it has the focus again.
        leaveApp()
        copyElsewhere(fresh())
        await("the test passed") { AutoMode.test.value == TestState.PASSED }
        backToApp()
        // The test reads only, and the app does not send what it has read.
        assertNothingSent()
        assertShown(text(R.string.auto_test_passed))
        tap(text(R.string.auto_send))
        await("on") { AutoMode.state.value == AutoState.ACTIVE }
        closeApp()
        val text = fresh()
        copyElsewhere(text)
        assertReceived(text)
        awaitNoWindow()
    }

    @Test
    fun copiesArriveAndSensitiveOnesDoNot() = runBlocking {
        switchedOn()
        val first = fresh()
        copyElsewhere(first)
        assertReceived(first)
        copyElsewhere(fresh(), sensitive = true)
        assertNothingSent()
        val last = fresh()
        copyElsewhere(last)
        assertReceived(last)
        awaitNoWindow()

        // Nothing of the clips or of the log's lines is in our own log.
        val log = shell("logcat -d --pid=${Process.myPid()}")
        assertFalse(sent(first) in log)
        assertFalse(sent(last) in log)
        assertFalse("Denying clipboard access" in log)
    }

    /** Writing a received clip is refused to our own listener too: the watchdog counts on it. */
    @Test
    fun aReceivedClipIsNotSentBackAndShowsInTheLog() = runBlocking {
        switchedOn()
        val windows = AutoReadActivity.created
        val since = System.currentTimeMillis() / 1000
        repeat(3) {
            val text = fresh()
            peer.send(text)
            awaitText(text)
            delay(3.seconds)
        }
        assertTrue("something came back", peer.received.tryReceive().isFailure)
        val log = shell("logcat -d -v epoch -T $since.000 ClipboardService:* *:S")
        assertTrue(
            "no line for our own write",
            log.lineSequence().any { isDenial(it, context.packageName) },
        )
        assertEquals(AutoState.ACTIVE, AutoMode.state.value)
        assertEquals("a window for our own write", windows, AutoReadActivity.created)
    }

    @Test
    fun anImageCopiedInAnotherAppArrives() = runBlocking {
        switchedOn()
        delay(1.seconds)
        copyElsewhere(theirs("png"))
        val got = withTimeout(WAIT) { peer.images.receive() }
        assertTrue("another image arrived", got.data.contentEquals(bytes("png")))
        delay(1.seconds)
        copyElsewhere(theirs("jpeg"))
        assertEquals(ImageFormat.PNG, withTimeout(WAIT) { peer.images.receive() }.format)
        awaitNoWindow()
    }

    @Test
    fun switchedOffNothingRunsAndNothingIsSent() = runBlocking {
        switchedOn()
        onMain { AutoMode.setEnabled(context, false) }
        assertFalse(AutoMode.running)
        copyElsewhere(fresh())
        assertNothingSent()
        assertEquals(AutoState.OFF, AutoMode.state.value)
    }

    @Test
    fun aMissingPermissionShowsInTheState() = runBlocking {
        overlay(false)
        onMain {
            preferences(context).edit().putString("auto_tested", Build.FINGERPRINT).commit()
            AutoMode.setEnabled(context, true)
        }
        openApp()
        assertEquals(AutoState.NO_PERMISSION, AutoMode.state.value)
        assertFalse(AutoMode.running)
        assertShown(text(R.string.auto_state_permission))
    }

    @Test
    fun aDeadChildIsPausedUntilTheAppIsOpened() = runBlocking {
        switchedOn()
        onMain { AutoMode.killChild() }
        if (Build.VERSION.SDK_INT >= 33) {
            await("paused") { AutoMode.state.value == AutoState.PAUSED }
            assertFalse(AutoMode.running)
            copyElsewhere(fresh())
            assertNothingSent()
            openApp()
            allowLogs { AutoMode.state.value == AutoState.ACTIVE }
            closeApp()
        } else {
            await("started again") { AutoMode.state.value == AutoState.ACTIVE }
        }
        // The copy made while paused is not new any more for the watcher, only for opening.
        while (peer.received.tryReceive().isSuccess) Unit
        val text = fresh()
        copyElsewhere(text)
        assertReceived(text)
    }
}

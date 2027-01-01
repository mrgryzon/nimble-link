// SPDX-License-Identifier: GPL-3.0-or-later
package io.github.mrgryzon.nibble

import android.app.Activity
import android.app.ActivityOptions
import android.app.Notification
import android.app.NotificationManager
import android.app.PendingIntent
import android.os.Build
import io.github.mrgryzon.nibble.core.ffi.PeerGrants
import io.github.mrgryzon.nibble.core.ffi.PeerGrantsChange
import io.github.mrgryzon.nibble.core.ffi.ReceiveMode
import io.github.mrgryzon.nibble.core.ffi.SendMode
import io.github.mrgryzon.nibble.core.ffi.Sensitivity
import java.util.UUID
import kotlin.time.Duration.Companion.seconds
import kotlinx.coroutines.delay
import kotlinx.coroutines.runBlocking
import kotlinx.coroutines.withTimeout
import org.junit.After
import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertNull
import org.junit.Assert.assertTrue
import org.junit.Before
import org.junit.Test

private fun fresh() = "waiting ${UUID.randomUUID()}"

private val notifications get() = context.getSystemService(NotificationManager::class.java)

private fun Notification.title() = extras.getCharSequence(Notification.EXTRA_TITLE)?.toString()

private fun Notification.body() = extras.getCharSequence(Notification.EXTRA_TEXT)?.toString()

/** Copies that wait, and sending by hand, with a real node and a second one. */
class WaitingClipTest {
    private var wanted = true
    private var previews = true
    private lateinit var other: OtherDevice
    private var activity: Activity? = null

    @Before
    fun setUp() = runBlocking {
        requireLocalNetwork()
        if (Build.VERSION.SDK_INT >= 33) {
            instrumentation.uiAutomation.grantRuntimePermission(
                context.packageName,
                android.Manifest.permission.POST_NOTIFICATIONS,
            )
        }
        shell("input keyevent KEYCODE_WAKEUP")
        shell("wm dismiss-keyguard")
        wanted = syncWanted(context)
        previews = previewsWanted(context)
        onMain { savePreviewsWanted(context, true) }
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
        shell("input keyevent KEYCODE_WAKEUP")
        shell("wm dismiss-keyguard")
        other.close()
        saveSyncWanted(context, true)
        request(true)
        assertRunning()
        onMain { NodeRunner.peers.value.forEach { NodeRunner.unpair(it.id) } }
        await("no peers") { NodeRunner.peers.value.isEmpty() }
        saveSyncWanted(context, wanted)
        request(false)
        assertStopped()
        onMain {
            savePreviewsWanted(context, previews)
            clipboard().clearPrimaryClip()
        }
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

    private suspend fun set(change: PeerGrantsChange) {
        onMain { NodeRunner.changeGrants(other.id, change) }
        await("the change") {
            val grants = NodeRunner.peers.value.single { it.id == other.id }.grants
            (change.send ?: grants.send) == grants.send &&
                (change.receive ?: grants.receive) == grants.receive &&
                (change.receiveSensitive ?: grants.receiveSensitive) == grants.receiveSensitive
        }
    }

    private suspend fun ask() = set(PeerGrantsChange(receive = ReceiveMode.ASK))

    private fun notice(): Notification? = notifications.activeNotifications
        .singleOrNull { it.tag == "clip:${other.id}" }?.notification

    private suspend fun awaitNotice(what: String, condition: (Notification) -> Boolean): Notification {
        await(what) { notice()?.let(condition) == true }
        return checkNotNull(notice())
    }

    private suspend fun awaitNoNotice() = await("no notification") { notice() == null }

    /** [text] waits, and its notification shows it. */
    private suspend fun waits(text: String): Notification {
        other.send(text)
        await("it waits") { NodeRunner.waiting.value.singleOrNull()?.text == text }
        return awaitNotice("its notification") { it.body() == text }
    }

    private fun Notification.button(title: Int): Notification.Action =
        actions.single { it.title.toString() == text(title) }

    private fun press(intent: PendingIntent) {
        if (Build.VERSION.SDK_INT >= 34) {
            val options = ActivityOptions.makeBasic().setPendingIntentBackgroundActivityStartMode(
                ActivityOptions.MODE_BACKGROUND_ACTIVITY_START_ALLOWED,
            )
            intent.send(options.toBundle())
        } else {
            intent.send()
        }
    }

    private suspend fun assertNothingArrivedThere() {
        delay(2.seconds)
        assertTrue("something arrived there", other.received.tryReceive().isFailure)
    }

    @Test
    fun theDevicePageHasTheChoices() = runBlocking {
        open()
        tap("Test PC")
        assertShown(text(R.string.grant_send))
        tap(text(R.string.send_manual))
        await("by hand") { NodeRunner.peers.value.single().grants.send == SendMode.MANUAL }
        tap(text(R.string.receive_ask), under = text(R.string.grant_receive))
        await("asking") { NodeRunner.peers.value.single().grants.receive == ReceiveMode.ASK }
        tap(text(R.string.send_never))
        tap(text(R.string.passwords))
        assertFalse(enabled(text(R.string.grant_send_passwords)))
        assertTrue(enabled(text(R.string.grant_receive_passwords)))
    }

    @Test
    fun theNotificationHidesTheTextFromTheLockScreenAndCopyTakesIt() = runBlocking {
        ask()
        copy("before")
        val text = fresh()
        val notification = waits(text)
        assertEquals(text(R.string.clip_text_from, "Test PC"), notification.title())
        assertEquals(Notification.VISIBILITY_PRIVATE, notification.visibility)
        val public = checkNotNull(notification.publicVersion)
        assertEquals(text(R.string.clip_public), public.title())
        assertNull(public.body())
        val copy = notification.button(R.string.action_copy)
        if (Build.VERSION.SDK_INT >= 31) {
            assertTrue(copy.isAuthenticationRequired)
            assertFalse(notification.button(R.string.action_discard).isAuthenticationRequired)
            assertTrue(copy.actionIntent.isImmutable)
        }
        // Not written on its own.
        open()
        assertEquals("before", readClipboard()?.getItemAt(0)?.text?.toString())
        assertShown(text)
        closeApp()
        // Opening the app sent "before".
        delay(2.seconds)
        while (other.received.tryReceive().isSuccess) Unit

        press(copy.actionIntent)
        awaitNoNotice()
        await("nothing waits") { NodeRunner.waiting.value.isEmpty() }
        open()
        awaitText(text)
        // It is not sent back, not even by the button.
        tap(text(R.string.action_send_clipboard))
        assertNothingArrivedThere()
    }

    @Test
    fun theCardCopiesAndDiscards() = runBlocking {
        ask()
        open()
        val link = "https://example.org/${UUID.randomUUID()}"
        waits(link)
        assertShown(text(R.string.clip_text_from, "Test PC"))
        assertShown(link)
        assertShown(text(R.string.action_share))
        assertShown(text(R.string.action_open_link))
        tap(text(R.string.action_copy))
        awaitText(link)
        awaitNoNotice()
        // Not with await: the screen cannot be looked at from the main thread.
        assertTrue("the card stays", until(20.seconds) { !shown(link) })

        val text = fresh()
        waits(text)
        assertShown(text)
        assertFalse(shown(text(R.string.action_open_link)))
        tap(text(R.string.action_discard))
        await("discarded") { NodeRunner.waiting.value.isEmpty() }
        awaitNoNotice()
        assertEquals(link, readClipboard()?.getItemAt(0)?.text?.toString())
    }

    @Test
    fun oldButtonsDoNothingToANewerItem() = runBlocking {
        ask()
        copy("before")
        val first = waits(fresh())
        val newer = fresh()
        waits(newer)
        press(first.button(R.string.action_discard).actionIntent)
        press(first.button(R.string.action_copy).actionIntent)
        delay(2.seconds)
        assertEquals(newer, NodeRunner.waiting.value.singleOrNull()?.text)
        assertEquals(newer, notice()?.body())
        // The clipboard can only be looked at with a window of ours, which sends nothing here.
        set(PeerGrantsChange(send = SendMode.NEVER))
        open()
        assertEquals("before", readClipboard()?.getItemAt(0)?.text?.toString())

        press(notice()!!.button(R.string.action_discard).actionIntent)
        await("discarded") { NodeRunner.waiting.value.isEmpty() }
        awaitNoNotice()
    }

    @Test
    fun withPreviewsOffOnlyTheKindAndSizeShow() = runBlocking {
        ask()
        val text = fresh()
        waits(text)
        onMain { savePreviewsWanted(context, false) }
        val notification = awaitNotice("no text") { it.body() != text }
        assertEquals(text(R.string.clip_text_from, "Test PC"), notification.title())
        assertFalse(text in notification.extras.toString())
        assertTrue(notification.body()!!.startsWith("Text, "))
        onMain { savePreviewsWanted(context, true) }
        awaitNotice("the text again") { it.body() == text }
        Unit
    }

    @Test
    fun theTextIsNotInTheNotificationWhileTheScreenIsOff() = runBlocking {
        ask()
        val text = fresh()
        waits(text)
        shell("input keyevent KEYCODE_SLEEP")
        awaitNotice("no text") { it.body() != text }
        shell("input keyevent KEYCODE_WAKEUP")
        shell("wm dismiss-keyguard")
        awaitNotice("the text again") { it.body() == text }
        Unit
    }

    @Test
    fun aPasswordIsNeverShown() = runBlocking {
        set(PeerGrantsChange(receive = ReceiveMode.ASK, receiveSensitive = true))
        val id = assertRunning().identity().deviceId
        other.setPeerGrants(
            id,
            PeerGrants(SendMode.AUTO, ReceiveMode.AUTO, sendSensitive = true, receiveSensitive = false),
        )
        val secret = fresh()
        // The other one learns a moment later that passwords are taken here.
        withTimeout(WAIT) {
            while (NodeRunner.waiting.value.isEmpty()) {
                delay(1.seconds)
                other.send(secret, Sensitivity.SENSITIVE)
                delay(1.seconds)
            }
        }
        val notification = awaitNotice("its notification") { true }
        assertEquals(text(R.string.clip_password_from, "Test PC"), notification.title())
        assertEquals(text(R.string.clip_password), notification.body())
        assertFalse(secret in notification.extras.toString())
        open()
        assertShown(text(R.string.clip_password_from, "Test PC"))
        assertFalse(shown(secret))
        assertFalse(shown(text(R.string.action_share)))
    }

    @Test
    fun turningSyncOffDropsWhatWaits() = runBlocking {
        ask()
        val notification = waits(fresh())
        saveSyncWanted(context, false)
        request(false)
        assertStopped()
        assertTrue(NodeRunner.waiting.value.isEmpty())
        awaitNoNotice()
        // A button that was still there says so and turns nothing on.
        press(notification.button(R.string.action_discard).actionIntent)
        press(notification.button(R.string.action_copy).actionIntent)
        delay(2.seconds)
        assertStopped()
    }

    @Test
    fun anotherWifiNetworkKeepsWhatWaits() = runBlocking {
        ask()
        val text = fresh()
        waits(text)
        try {
            wifi(false)
            await("waiting for Wi-Fi") { SyncService.state.value == SyncState.NoWifi }
            assertEquals(text, NodeRunner.waiting.value.singleOrNull()?.text)
            assertEquals(text, notice()?.body())
        } finally {
            wifi(true)
            awaitWifi()
        }
        assertRunning()
        assertEquals(text, NodeRunner.waiting.value.singleOrNull()?.text)
        open()
        tap(text(R.string.action_copy))
        awaitText(text)
        awaitNoNotice()
    }

    @Test
    fun openingTheAppSendsNothingToAByHandDevice() = runBlocking {
        set(PeerGrantsChange(send = SendMode.MANUAL))
        val text = fresh()
        copy(text)
        open()
        assertNothingArrivedThere()
        tap(text(R.string.action_send_clipboard))
        assertEquals(text, withTimeout(WAIT) { other.received.receive() })
    }
}

// SPDX-License-Identifier: GPL-3.0-or-later
package io.github.mrgryzon.nibble

import android.Manifest
import android.app.Activity
import android.app.ActivityManager
import android.app.ActivityOptions
import android.app.Application
import android.app.NotificationManager
import android.content.ClipData
import android.content.ComponentName
import android.content.Intent
import android.net.Uri
import android.os.Build
import android.os.Bundle
import android.os.PersistableBundle
import android.os.PowerManager
import android.os.SystemClock
import io.github.mrgryzon.nibble.core.ffi.ImageFormat
import io.github.mrgryzon.nibble.core.ffi.PeerState
import java.util.UUID
import java.util.concurrent.ConcurrentHashMap
import kotlin.time.Duration.Companion.seconds
import kotlinx.coroutines.delay
import kotlinx.coroutines.runBlocking
import kotlinx.coroutines.withTimeout
import kotlinx.coroutines.withTimeoutOrNull
import org.junit.After
import org.junit.AfterClass
import org.junit.Assert.assertEquals
import org.junit.Assert.assertTrue
import org.junit.Before
import org.junit.Test

private fun fresh() = "clip ${UUID.randomUUID()}"

private fun sendText(action: String, key: String, text: CharSequence) = Intent(action)
    .setType("text/plain")
    .setPackage(context.packageName)
    .addFlags(Intent.FLAG_ACTIVITY_NEW_TASK)
    .putExtra(key, text)

private fun share(text: CharSequence) =
    context.startActivity(sendText(Intent.ACTION_SEND, Intent.EXTRA_TEXT, text))

private suspend fun copyMarked(text: String, key: String) = onMain {
    val data = ClipData.newPlainText("test", text)
    data.description.extras = PersistableBundle().apply { putBoolean(key, true) }
    clipboard().setPrimaryClip(data)
}

/** The activities that exist, by class name. */
private val live = ConcurrentHashMap<Activity, String>()

private object Tracker : Application.ActivityLifecycleCallbacks {
    /** How many windows that read the clipboard there have been. */
    @Volatile
    var readers = 0
        private set

    override fun onActivityCreated(activity: Activity, state: Bundle?) {
        live[activity] = activity.javaClass.simpleName
        if (activity is SendClipboardActivity) readers++
    }

    override fun onActivityDestroyed(activity: Activity) {
        live.remove(activity)
    }

    override fun onActivityStarted(activity: Activity) = Unit

    override fun onActivityResumed(activity: Activity) = Unit

    override fun onActivityPaused(activity: Activity) = Unit

    override fun onActivityStopped(activity: Activity) = Unit

    override fun onActivitySaveInstanceState(activity: Activity, state: Bundle) = Unit
}

/** The ways of sending from the phone. One pairing serves all tests. */
class SendTest {
    companion object {
        private var paired: OtherDevice? = null
        private var wanted = true

        @AfterClass
        @JvmStatic
        fun unpair(): Unit = runBlocking {
            val other = paired ?: return@runBlocking
            paired = null
            other.close()
            request(true)
            assertRunning()
            onMain { NodeRunner.peers.value.forEach { NodeRunner.unpair(it.id) } }
            await("no peers") { NodeRunner.peers.value.isEmpty() }
            saveSyncWanted(context, wanted)
            request(false)
            assertStopped()
            onMain { clipboard().clearPrimaryClip() }
            shell("cmd statusbar remove-tile ${tile()}")
        }

        private fun tile() =
            ComponentName(context, SendTileService::class.java).flattenToShortString()
    }

    private val application = context.applicationContext as Application
    private lateinit var other: OtherDevice

    @Before
    fun setUp() = runBlocking {
        requireLocalNetwork()
        if (Build.VERSION.SDK_INT >= 33) {
            instrumentation.uiAutomation.grantRuntimePermission(
                context.packageName,
                Manifest.permission.POST_NOTIFICATIONS,
            )
        }
        application.registerActivityLifecycleCallbacks(Tracker)
        shell("input keyevent KEYCODE_WAKEUP")
        shell("wm dismiss-keyguard")
        if (paired == null) wanted = syncWanted(context)
        saveSyncWanted(context, true)
        onMain { clipboard().clearPrimaryClip() }
        request(true)
        assertRunning()
        other = paired ?: pair()
        awaitConnected()
        // What an earlier test left.
        while (other.received.tryReceive().isSuccess) Unit
        while (other.images.tryReceive().isSuccess) Unit
    }

    @After
    fun tearDown() = runBlocking {
        onMain { live.keys.forEach { it.finish() } }
        await("no windows") { live.isEmpty() }
        application.unregisterActivityLifecycleCallbacks(Tracker)
    }

    private suspend fun pair(): OtherDevice {
        val started = OtherDevice.start()
        paired = started
        onMain { NodeRunner.openPairingWindow() }
        await("our code") { NodeRunner.pairing.value is PairingState.Window }
        started.pair((NodeRunner.pairing.value as PairingState.Window).link)
        await("paired") { NodeRunner.peers.value.any { it.id == started.id } }
        other = started
        awaitConnected()
        onMain { NodeRunner.dismissPairing() }
        return started
    }

    private suspend fun awaitConnected() {
        withTimeout(WAIT) {
            while (!connected() || other.peers.value.none { it.state == PeerState.CONNECTED }) {
                delay(50)
            }
        }
    }

    private fun connected() =
        NodeRunner.peers.value.any { it.id == other.id && it.state == PeerState.CONNECTED }

    private suspend fun assertReceived(text: String) {
        val got = withTimeout(WAIT) { other.received.receive() }
        // No text in the message: it may be huge.
        assertTrue("another text arrived", got == text)
    }

    private suspend fun assertImage(data: ByteArray, format: ImageFormat = ImageFormat.PNG) {
        val got = withTimeout(WAIT) { other.images.receive() }
        assertEquals(format, got.format)
        assertTrue("another image arrived", got.data.contentEquals(data))
    }

    /** No window of a send is left, and no task that still holds one. */
    private suspend fun awaitSent() {
        await("the send windows gone") { live.values.none { it.startsWith("Send") } }
        // The system may still list the newest excluded task, without an activity.
        await("the send tasks gone") {
            context.getSystemService(ActivityManager::class.java).appTasks.none {
                val top = it.taskInfo?.topActivity?.className.orEmpty()
                "Send" in top.substringAfterLast('.')
            }
        }
    }

    /** Sends are one after the other: if something went before this, it arrives first. */
    private suspend fun assertNothingSent() {
        awaitSent()
        val canary = fresh()
        share(canary)
        assertReceived(canary)
        assertTrue("an image was sent", other.images.tryReceive().isFailure)
        awaitSent()
    }

    private fun tapNotification() {
        val notification = context.getSystemService(NotificationManager::class.java)
            .activeNotifications.single { it.id == 1 }.notification
        val action = notification.actions.first()
        assertEquals("Send clipboard", action.title.toString())
        if (Build.VERSION.SDK_INT >= 31) assertTrue(action.isAuthenticationRequired)
        if (Build.VERSION.SDK_INT >= 34) {
            val options = ActivityOptions.makeBasic().setPendingIntentBackgroundActivityStartMode(
                ActivityOptions.MODE_BACKGROUND_ACTIVITY_START_ALLOWED,
            )
            action.actionIntent.send(options.toBundle())
        } else {
            action.actionIntent.send()
        }
    }

    private suspend fun openApp(): Activity {
        val intent = Intent(context, MainActivity::class.java).addFlags(Intent.FLAG_ACTIVITY_NEW_TASK)
        val opened = instrumentation.startActivitySync(intent)
        await("window focus") { opened.hasWindowFocus() }
        return opened
    }

    private suspend fun close(activity: Activity) {
        onMain { activity.finish() }
        await("the app closed") { activity.isDestroyed }
    }

    @Test
    fun theNotificationSends() = runBlocking {
        val text = " a leading space, 👍🏽 and\ttwo\r\nlines\n" + fresh()
        copy(text)
        tapNotification()
        assertReceived(text)
        awaitSent()
    }

    @Test
    fun theTileSendsButNoSensitiveClip() = runBlocking {
        val text = fresh()
        copy(text)
        // Added anew: the system keeps a stale tile after the app has been installed again.
        shell("cmd statusbar remove-tile ${tile()}")
        shell("cmd statusbar add-tile ${tile()}")
        // The system takes a moment to take up a new tile.
        var got: String? = null
        for (attempt in 1..10) {
            tapTile()
            got = withTimeoutOrNull(3.seconds) { other.received.receive() }
            if (got != null) break
        }
        assertEquals(text, got)
        shell("cmd statusbar collapse")
        awaitSent()

        copyMarked(fresh(), "android.content.extra.IS_SENSITIVE")
        val before = Tracker.readers
        tapTile()
        await("the tile's window") { Tracker.readers > before }
        shell("cmd statusbar collapse")
        assertNothingSent()
    }

    private fun tapTile() {
        shell("cmd statusbar expand-settings")
        shell("cmd statusbar click-tile ${tile()}")
    }

    @Test
    fun sharedAndSelectedTextIsSent() = runBlocking {
        copy("not this")
        val shared = fresh()
        share(shared)
        assertReceived(shared)
        val selected = fresh()
        context.startActivity(
            sendText(Intent.ACTION_PROCESS_TEXT, Intent.EXTRA_PROCESS_TEXT, selected),
        )
        assertReceived(selected)
        awaitSent()
        val labels = context.packageManager
            .queryIntentActivities(Intent(Intent.ACTION_PROCESS_TEXT).setType("text/plain"), 0)
            .filter { it.activityInfo.packageName == context.packageName }
            .map { it.loadLabel(context.packageManager).toString() }
        assertEquals(listOf("Send to my devices"), labels)
    }

    @Test
    fun openingTheAppSendsANewClipOnce() = runBlocking {
        val text = fresh()
        copy(text)
        val first = openApp()
        assertReceived(text)
        close(first)
        openApp()
        assertNothingSent()
    }

    @Test
    fun aClipSentByTapIsNotSentAgainOnOpen() = runBlocking {
        val text = fresh()
        copy(text)
        tapNotification()
        assertReceived(text)
        awaitSent()
        openApp()
        assertNothingSent()
    }

    @Test
    fun whatMayNotLeaveIsNotSent() = runBlocking {
        val cases: List<suspend () -> Unit> = listOf(
            { copyMarked(fresh(), "android.content.extra.IS_SENSITIVE") },
            { copyMarked(fresh(), markerKey(context)) },
            { copy("nibble://pair?v=1&pk=AAAA") },
            { copy("") },
            {
                onMain {
                    val uri = Uri.parse("content://nothing/here")
                    clipboard().setPrimaryClip(ClipData.newRawUri("test", uri))
                }
            },
            { onMain { clipboard().clearPrimaryClip() } },
        )
        for (case in cases) {
            case()
            tapNotification()
            assertNothingSent()
            case()
            val app = openApp()
            assertNothingSent()
            close(app)
        }
    }

    /** As the tile does after unlocking before API 34: the window is stopped before its focus. */
    @Test
    fun aSendAskedForBeforeTheScreenIsBackStillGoes() = runBlocking {
        val text = fresh()
        copy(text)
        val before = Tracker.readers
        shell("input keyevent KEYCODE_SLEEP")
        try {
            val power = context.getSystemService(PowerManager::class.java)
            await("the screen off") { !power.isInteractive }
            // The windows are told after that.
            delay(2.seconds)
            context.startActivity(sendClipboardIntent(context))
            await("the send window") { Tracker.readers > before }
            delay(1.seconds)
        } finally {
            shell("input keyevent KEYCODE_WAKEUP")
            shell("wm dismiss-keyguard")
        }
        assertReceived(text)
        awaitSent()
    }

    @Test
    fun startedTwiceAtOnce() = runBlocking {
        val text = fresh()
        copy(text)
        context.startActivity(sendClipboardIntent(context))
        context.startActivity(sendClipboardIntent(context))
        assertReceived(text)
        awaitSent()
    }

    @Test
    fun hostileIntentsSendNothing() = runBlocking {
        copy("not to be read")
        fun intent(action: String?) = Intent(context, SendTextActivity::class.java)
            .setAction(action)
            .addFlags(Intent.FLAG_ACTIVITY_NEW_TASK)
        val intents = listOf(
            intent(null),
            intent(Intent.ACTION_MAIN),
            intent(Intent.ACTION_VIEW).putExtra(Intent.EXTRA_TEXT, "no"),
            intent(Intent.ACTION_SEND),
            intent(Intent.ACTION_SEND).putExtra(Intent.EXTRA_TEXT, ""),
            intent(Intent.ACTION_SEND).putExtra(Intent.EXTRA_TEXT, 5),
            intent(Intent.ACTION_SEND).putExtra(Intent.EXTRA_TEXT, byteArrayOf(1, 2)),
            intent(Intent.ACTION_SEND).putExtra(Intent.EXTRA_TEXT, Bundle()),
            intent(Intent.ACTION_SEND).putExtra(Intent.EXTRA_PROCESS_TEXT, "no"),
            intent(Intent.ACTION_PROCESS_TEXT).putExtra(Intent.EXTRA_TEXT, "no"),
        )
        for (each in intents) context.startActivity(each)
        assertNothingSent()
    }

    /**
     * The core's limit of 1 MiB cannot be reached from here: neither the clipboard nor an intent
     * carries that much through Binder.
     */
    @Test
    fun aLongTextArrives() = runBlocking {
        val long = "0123456789 abcdefghij\n".repeat(10_000)
        copy(long)
        tapNotification()
        assertReceived(long)
        share(long.take(100_000))
        assertReceived(long.take(100_000))
        assertTrue(runCatching { copy("x".repeat((1 shl 20) + 1)) }.isFailure)
    }

    @Test
    fun nothingIsSentWhileSyncIsOff() = runBlocking {
        copy(fresh())
        saveSyncWanted(context, false)
        request(false)
        assertStopped()
        context.startActivity(sendClipboardIntent(context))
        share(fresh())
        awaitSent()
        assertStopped()
        onMain { clipboard().clearPrimaryClip() }
        saveSyncWanted(context, true)
        request(true)
        assertRunning()
        awaitConnected()
        assertNothingSent()
    }

    @Test
    fun anotherAppsImageIsSentByEveryWay() = runBlocking {
        copyElsewhere(theirs("png"))
        tapNotification()
        assertImage(bytes("png"))
        awaitSent()

        copyElsewhere(theirs("animated"))
        val app = openApp()
        assertImage(bytes("animated"), ImageFormat.GIF)
        close(app)

        shareElsewhere(theirs("png"))
        assertImage(bytes("png"))
        awaitSent()

        // A JPEG arrives as a PNG.
        shareElsewhere(theirs("jpeg"))
        val got = withTimeout(WAIT) { other.images.receive() }
        assertEquals(ImageFormat.PNG, got.format)
        assertEquals(SourceFormat.PNG, sniff(got.data))
        awaitSent()

        // The last one, by the tile's and the notification's window: text after image.
        val text = fresh()
        copy(text)
        tapNotification()
        assertReceived(text)
        copyElsewhere(theirs("png"))
        tapNotification()
        assertImage(bytes("png"))
        awaitSent()
    }

    @Test
    fun imagesThatMayNotLeaveAreNotSent() = runBlocking {
        val own = Uri.parse("content://${context.packageName}.clips/clips/a.png")
        val cases: List<suspend () -> Unit> = listOf(
            { copyElsewhere(theirs("png"), sensitive = true) },
            { copyElsewhere(theirs("big")) },
            { copyElsewhere(theirs("broken")) },
            { copyUri(own) },
        )
        for (case in cases) {
            case()
            tapNotification()
            assertNothingSent()
        }
        val hostile = listOf(
            Uri.parse("file:///proc/self/maps"),
            own,
            Uri.parse("content://no.such.provider/x"),
        )
        for (uri in hostile) {
            context.startActivity(shareImage(uri))
        }
        context.startActivity(shareImage(null))
        context.startActivity(shareImage(null).putExtra(Intent.EXTRA_STREAM, "no"))
        assertNothingSent()
    }

    private suspend fun copyUri(uri: Uri) = onMain {
        val data = ClipData("test", arrayOf("image/png"), ClipData.Item(uri))
        clipboard().setPrimaryClip(data)
    }

    private fun shareImage(uri: Uri?) = Intent(context, SendTextActivity::class.java)
        .setAction(Intent.ACTION_SEND)
        .setType("image/png")
        .addFlags(Intent.FLAG_ACTIVITY_NEW_TASK)
        .apply { if (uri != null) putExtra(Intent.EXTRA_STREAM, uri) }

    @Test
    fun aProviderThatHangsDoesNotStopLaterSends() = runBlocking {
        copyElsewhere(theirs("hang"))
        tapNotification()
        assertNothingSent()
    }

    @Test
    fun anImageOfTheLargestSizeIsSent() = runBlocking {
        copyElsewhere(theirs("max"))
        val data = bytes("max")
        val before = Peak.reset()
        val start = SystemClock.elapsedRealtime()
        tapNotification()
        assertImage(data)
        measured(
            "out: ${data.size} bytes from the tap to the other node in " +
                "${SystemClock.elapsedRealtime() - start} ms, resident $before -> ${Peak.read()} MB " +
                "(both nodes and the test's copy in one process)",
        )
        awaitSent()
    }

    /** As after the process has been killed: sync is wanted, but nothing runs yet. */
    @Test
    fun aSendStartsSync() = runBlocking {
        request(false)
        assertStopped()
        val text = fresh()
        share(text)
        assertReceived(text)
        assertRunning()
        awaitSent()
    }

    @Test
    fun whatIsSentWithNoDeviceConnectedArrivesLater() = runBlocking {
        val text = fresh()
        other.stop()
        try {
            await("not connected") { !connected() }
            copy(text)
            tapNotification()
            awaitSent()
        } finally {
            other.open()
        }
        assertReceived(text)
    }

    @Test
    fun theSameTextFromThereIsWrittenAgain() = runBlocking {
        val text = fresh()
        other.send(text)
        awaitText(text)
        copy("something else")
        other.send(text)
        awaitText(text)
    }
}

// SPDX-License-Identifier: GPL-3.0-or-later
package io.github.mrgryzon.nibble

import android.Manifest
import android.app.Activity
import android.app.Notification
import android.app.NotificationManager
import android.content.ContentValues
import android.app.UiAutomation
import android.content.Intent
import android.graphics.Bitmap
import android.graphics.Rect
import android.net.Uri
import android.os.Build
import android.os.SystemClock
import android.provider.DocumentsContract
import android.provider.MediaStore
import android.util.Log
import android.view.InputDevice
import android.view.MotionEvent
import android.view.inspector.WindowInspector
import io.github.mrgryzon.nibble.core.ffi.FileAccess
import io.github.mrgryzon.nibble.core.ffi.FileEvent
import io.github.mrgryzon.nibble.core.ffi.FileFailure
import io.github.mrgryzon.nibble.core.ffi.FilePhase
import io.github.mrgryzon.nibble.core.ffi.FileTransfer
import io.github.mrgryzon.nibble.core.ffi.PeerGrantsChange
import io.github.mrgryzon.nibble.core.ffi.PeerState
import java.io.File
import java.util.UUID
import kotlin.time.Duration.Companion.minutes
import kotlinx.coroutines.delay
import kotlinx.coroutines.runBlocking
import kotlinx.coroutines.withTimeout
import org.junit.After
import org.junit.AfterClass
import org.junit.Assert.assertEquals
import org.junit.Assert.assertTrue
import org.junit.Before
import org.junit.Test

private const val BIG = 150L shl 20
private val LONG_WAIT = 2.minutes

private fun notifications() =
    context.getSystemService(NotificationManager::class.java).activeNotifications

private fun notification(tag: String): Notification? =
    notifications().lastOrNull { it.tag == tag }?.notification

private suspend fun awaitNotification(tag: String): Notification {
    await("a \"$tag\" notification") { notification(tag) != null }
    return notification(tag)!!
}

/** Those of files have a tag; the service's own has none. */
private fun cancelFileNotifications() {
    val manager = context.getSystemService(NotificationManager::class.java)
    notifications().filter { it.tag != null }.forEach { manager.cancel(it.tag, it.id) }
}

private val Notification.title get() = extras.getCharSequence(Notification.EXTRA_TITLE).toString()
private val Notification.lines get() = extras.getCharSequence(Notification.EXTRA_BIG_TEXT).toString()

/** Files both ways between the app and a second node. One pairing serves all tests. */
class FileTransferTest {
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
        }
    }

    private lateinit var other: OtherDevice
    private val run = UUID.randomUUID().toString().take(8)
    private val me get() = NodeRunner.node!!.identity().deviceId

    @Before
    fun setUp() = runBlocking {
        requireLocalNetwork()
        if (Build.VERSION.SDK_INT >= 33) {
            instrumentation.uiAutomation.grantRuntimePermission(
                context.packageName,
                Manifest.permission.POST_NOTIFICATIONS,
            )
        }
        shell("input keyevent KEYCODE_WAKEUP")
        shell("wm dismiss-keyguard")
        if (paired == null) wanted = syncWanted(context)
        saveSyncWanted(context, true)
        request(true)
        assertRunning()
        other = paired ?: OtherDevice.start().also {
            paired = it
            pairWith(it)
        }
        awaitConnected()
        access(FileAccess.SAVE)
        while (other.fileEvents.tryReceive().isSuccess) Unit
        onMain { NodeRunner.dismissOutcome() }
        names(RECEIVED).filter { "nibble-" in it }.forEach { sh("rm \"$RECEIVED/$it\"") }
        cancelFileNotifications()
    }

    @After
    fun tearDown(): Unit = runBlocking {
        // A test that failed leaves nothing running for the next one.
        while (shown(text(R.string.send_ask_why))) tap(text(R.string.action_cancel))
        onMain { NodeRunner.transfers.value.forEach { NodeRunner.cancelFiles(it.id) } }
        await("no transfer left") { NodeRunner.transfers.value.isEmpty() }
        cancelFileNotifications()
        names(RECEIVED).filter { run in it }.forEach { sh("rm \"$RECEIVED/$it\"") }
    }

    private suspend fun awaitConnected() {
        await("connected") {
            NodeRunner.peers.value.any { it.id == other.id && it.state == PeerState.CONNECTED } &&
                other.peers.value.any { it.state == PeerState.CONNECTED }
        }
    }

    private suspend fun access(access: FileAccess) {
        onMain { NodeRunner.changeGrants(other.id, PeerGrantsChange(files = access)) }
        await("the setting") { NodeRunner.peers.value.any { it.id == other.id && it.files == access } }
    }

    /** The next transfer of the other device that is over. */
    private suspend fun over(): FileTransfer = withTimeout(LONG_WAIT) {
        var found: FileTransfer? = null
        while (found == null) found = (other.fileEvents.receive() as? FileEvent.Ended)?.transfer
        found
    }

    private suspend fun outcome(): Outcome {
        withTimeout(LONG_WAIT) { while (NodeRunner.outcome.value == null) delay(50) }
        return NodeRunner.outcome.value!!
    }

    private fun failures(t: FileTransfer) = (t.phase as FilePhase.Ended).failed.map { it.reason }

    @Test
    fun filesFromTheOtherDeviceArriveInDownloads() = runBlocking {
        val small = MadeUp("$run a.txt", 1000)
        val big = MadeUp("$run big.bin", BIG)
        val started = SystemClock.elapsedRealtime()
        other.sendFiles(me, small, MadeUp(".$run", 0), big)
        assertEquals(emptyList<FileFailure>(), failures(over()))
        Log.i("NibbleTest", "received $BIG bytes in ${SystemClock.elapsedRealtime() - started} ms")
        val done = outcome()
        assertEquals(listOf("$run a.txt", "_.$run", "$run big.bin"), done.saved)
        assertEquals(small.hash(), hash(File(RECEIVED, "$run a.txt")))
        assertEquals(big.hash(), hash(File(RECEIVED, "$run big.bin")))
        val notice = awaitNotification("done")
        assertEquals("3 files received from Test PC", notice.title)
        assertEquals("Open folder", notice.actions.single().title.toString())
        assertEquals(Notification.VISIBILITY_PRIVATE, notice.visibility)
        assertTrue(run !in notice.publicVersion.title)
        // Again: nothing is replaced.
        onMain { NodeRunner.dismissOutcome() }
        other.sendFiles(me, small)
        over()
        assertEquals(listOf("$run a (1).txt"), outcome().saved)
        assertEquals(small.hash(), hash(File(RECEIVED, "$run a.txt")))
        Unit
    }

    @Test
    fun aQuestionIsAnsweredFromTheNotification() = runBlocking {
        access(FileAccess.ASK)
        other.sendFiles(me, MadeUp("$run yes.txt", 10))
        val question = awaitNotification("ask")
        assertEquals("Test PC wants to send files", question.title)
        assertEquals(listOf("Accept", "Decline"), question.actions.map { it.title.toString() })
        if (Build.VERSION.SDK_INT >= 31) assertTrue(question.actions[0].isAuthenticationRequired)
        assertTrue(!File(RECEIVED, "$run yes.txt").exists())
        question.actions[0].actionIntent.send()
        assertEquals(emptyList<FileFailure>(), failures(over()))
        assertEquals(listOf("$run yes.txt"), outcome().saved)
        await("the question gone") { notification("ask") == null }

        other.sendFiles(me, MadeUp("$run no.txt", 10))
        awaitNotification("ask").actions[1].actionIntent.send()
        assertEquals(listOf(FileFailure.DECLINED), failures(over()))
        await("the question gone") { notification("ask") == null }

        // The other side takes it back.
        val id = other.sendFiles(me, MadeUp("$run gone.txt", 10))
        awaitNotification("ask")
        other.cancelFiles(id)
        await("the question gone") { notification("ask") == null }
        assertTrue(names(RECEIVED).none { "no.txt" in it && run in it })
    }

    @Test
    fun aDeviceThatMayNotSendIsTold() = runBlocking {
        access(FileAccess.OFF)
        other.sendFiles(me, MadeUp("$run off.txt", 10))
        assertEquals(listOf(FileFailure.NOT_ACCEPTED), failures(over()))
    }

    /** Sync off and on in the middle: the other device offers it again, and only the rest comes. */
    @Test
    fun aRestartInTheMiddleGoesOn() = runBlocking {
        val big = MadeUp("$run restart.bin", BIG)
        other.sendFiles(me, big)
        await("a part") {
            NodeRunner.transfers.value.any { it.doneBytes > (10uL shl 20) }
        }
        assertTrue(!File(RECEIVED, "$run restart.bin").exists())
        await("the progress notification") {
            notifications().any { it.id == 2 && it.notification.title == "Receiving from Test PC" }
        }
        saveSyncWanted(context, false)
        request(false)
        assertStopped()
        await("no progress notification") { notifications().none { it.id == 2 } }
        val unfinished = names(RECEIVED).filter { "nibble-" in it }
        assertEquals(unfinished.toString(), 1, unfinished.size)
        assertTrue(!File(RECEIVED, "$run restart.bin").exists())

        saveSyncWanted(context, true)
        request(true)
        assertRunning()
        assertEquals(emptyList<FileFailure>(), failures(over()))
        assertEquals(listOf("$run restart.bin"), outcome().saved)
        assertEquals(big.hash(), hash(File(RECEIVED, "$run restart.bin")))
        assertEquals(emptyList<String>(), names(RECEIVED).filter { "nibble-" in it })
        assertEquals(1, names(RECEIVED).count { run in it })
    }

    @Test
    fun cancellingDeletesTheUnfinishedFile() = runBlocking {
        other.sendFiles(me, MadeUp("$run stop.bin", BIG))
        await("a part") { NodeRunner.transfers.value.any { it.doneBytes > 0u } }
        val id = NodeRunner.transfers.value.single().id
        onMain { NodeRunner.cancelFiles(id) }
        assertEquals(listOf(FileFailure.CANCELLED_BY_PEER), failures(over()))
        await("nothing left") { names(RECEIVED).none { run in it || "nibble-" in it } }
    }

    /** An own MediaStore item: a file that is there and can be opened again, as a picker gives. */
    private fun item(name: String, text: String): Uri {
        val values = ContentValues().apply {
            put(MediaStore.MediaColumns.DISPLAY_NAME, name)
            put(MediaStore.MediaColumns.RELATIVE_PATH, "Download/$run/")
        }
        val uri = context.contentResolver.insert(
            MediaStore.Downloads.getContentUri(MediaStore.VOLUME_EXTERNAL_PRIMARY),
            values,
        )!!
        write(uri, text)
        return uri
    }

    private fun write(uri: Uri, text: String) =
        context.contentResolver.openOutputStream(uri, "wt")!!.use { it.write(text.toByteArray()) }

    private fun arrived(name: String) = File(other.disk.dir, name).readText()

    private fun removeItems(vararg uris: Uri) {
        uris.forEach { context.contentResolver.delete(it, null, null) }
        sh("rmdir $SHARED/Download/$run")
    }

    private fun copies() = File(context.cacheDir, "outgoing").walk().count { it.isFile }

    @Test
    fun filesOfShareStorageAreSentAsTheyAre() = runBlocking {
        val one = item("$run one.txt", "first")
        val two = item("$run two.txt", "second")
        try {
            SyncService.sendFiles(context, other.id, listOf(one, two))
            assertEquals(emptyList<FileFailure>(), failures(over()))
            assertEquals("first", arrived("$run one.txt"))
            assertEquals("second", arrived("$run two.txt"))
            assertEquals(0, copies())
        } finally {
            removeItems(one, two)
        }
    }

    /** What the other device gets is what was chosen, or nothing. */
    @Test
    fun aFileThatChangedWhileItWaitedIsNotSent() = runBlocking {
        val uri = item("$run changed.txt", "before")
        try {
            // Offline, so that the change is before the first byte.
            other.stop()
            await("not connected") {
                NodeRunner.peers.value.none { it.state == PeerState.CONNECTED }
            }
            SyncService.sendFiles(context, other.id, listOf(uri))
            await("waiting") {
                NodeRunner.transfers.value.singleOrNull()
                    ?.let { doing(it, false) == Doing.WAITING_DEVICE } == true
            }
            delay(50)
            write(uri, "afterwards")
            other.open()
            assertEquals(listOf(FileFailure.UNAVAILABLE), failures(over()))
            assertEquals(listOf(FileFailure.CHANGED), outcome().failed.map { it.second })
        } finally {
            removeItems(uri)
        }
    }

    /**
     * The other app's ShareActivity, started by the shell: before API 31 the system does not let
     * our process start something in the name of the test APK's context.
     */
    private fun startSharer(extras: String) {
        val helper = "${instrumentation.context.packageName}/io.github.mrgryzon.nibble.helper.ShareActivity"
        val said = shell("am start -n $helper $extras")
        check("Error" !in said) { said }
    }

    private fun share(vararg uris: String, file: Boolean = false, bare: Boolean = false) {
        val list = if (uris.size == 1) "--es uri ${uris[0]}" else "--esal uris ${uris.joinToString(",")}"
        startSharer("$list --ez file $file --ez bare $bare")
    }

    private val images = "content://io.github.mrgryzon.nibble.test.images"

    /** Several shared items, one of them a part of a file, which has to be copied. */
    @Test
    fun sharedFilesAreSentAndTheirCopiesDeleted() = runBlocking {
        share("$images/jpeg", "$images/slice")
        val sent = over()
        assertEquals(emptyList<FileFailure>(), failures(sent))
        assertEquals(listOf("jpeg", "slice"), sent.names)
        val png = io.github.mrgryzon.nibble.helper.ImageProvider.bytes("png")
        assertTrue(File(other.disk.dir, "slice").readBytes().contentEquals(png))
        await("the copies deleted") { copies() == 0 }

        // A single picture as a file: its bytes, not the clipboard.
        share("$images/webp", file = true)
        assertEquals(listOf("webp"), over().names)
        assertTrue(other.images.tryReceive().isFailure)
    }

    /**
     * A file that is read where it is: the permission to read it has to last while the files wait,
     * after the screen that was given it is gone.
     */
    @Test
    fun theRightToReadASharedFileLastsWhileItWaits() = runBlocking {
        other.stop()
        await("not connected") { NodeRunner.peers.value.none { it.state == PeerState.CONNECTED } }
        share("$images/still", file = true)
        await("waiting") {
            NodeRunner.transfers.value.singleOrNull()
                ?.let { doing(it, false) == Doing.WAITING_DEVICE } == true
        }
        assertEquals("no copy was made", 0, copies())
        // Long enough for the activities to be destroyed.
        delay(5_000)
        other.open()
        assertEquals(emptyList<FileFailure>(), failures(over()))
        assertTrue(
            File(other.disk.dir, "still").readBytes()
                .contentEquals(io.github.mrgryzon.nibble.helper.ImageProvider.bytes("jpeg")),
        )
    }

    /** With two devices the user picks one. */
    @Test
    fun withTwoDevicesTheShareAsks() = runBlocking {
        val second = OtherDevice.start(name = "Second PC")
        try {
            pairWith(second)
            awaitConnected()
            openMain()
            share("$images/png", "$images/jpeg")
            assertShown("Send to")
            tap("Test PC")
            assertEquals(listOf("png", "jpeg"), over().names)
            assertTrue(second.fileEvents.tryReceive().isFailure)
        } finally {
            val id = second.id
            second.close()
            onMain { NodeRunner.unpair(id) }
            await("one peer") { NodeRunner.peers.value.size == 1 }
        }
    }

    /** A provider that says nothing does not hold anything up for ever. */
    @Test
    fun aProviderThatSendsNothingIsGivenUp() = runBlocking {
        val before = NodeRunner.transfers.value.size
        share("$images/hang", "$images/jpeg")
        delay(40_000)
        assertEquals(before, NodeRunner.transfers.value.size)
        assertTrue(other.fileEvents.tryReceive().isFailure)
        assertEquals(0, copies())
    }

    @Test
    fun aDevicesPageShowsTheSettingAndTheTransfer() = runBlocking {
        val main = openMain()
        tap("Test PC")
        tap(text(R.string.files_ask), under = text(R.string.files_from_device))
        await("asks") { NodeRunner.peers.value.single().files == FileAccess.ASK }
        other.sendFiles(me, MadeUp("$run quarterly figures of the whole year, final version.pdf", 5 shl 20), MadeUp("$run b", 1))
        assertShown(text(R.string.files_state_asking))
        assertShown("From Test PC")
        assertShown("and 1 more")
        shot("device-asking")
        tap("Accept")
        over()
        assertShown("2 files received from Test PC")
        shot("device-received")
        assertShown("Open folder")
        tap("Open folder")
        await("the file manager") {
            "documentsui" in shell("dumpsys activity activities | grep -E topResumedActivity")
        }
        await("the folder") { shown("Nibble Link") }
        shot("open-folder")
        shell("input keyevent KEYCODE_BACK")
        // Else the next start only brings this task forward, on the device's page.
        onMain { main.finish() }
        openMain()
        tap(text(R.string.received_files))
        assertShown(DEFAULT_FOLDER)
        shot("folder")
        Unit
    }

    /** The shell as the other app: it names [uri] and gives no right to read it. */
    private fun named(uri: Any, entry: String = "SendFileActivity", type: String = "text/plain") =
        shell(
            "am start -n ${context.packageName}/.$entry -a android.intent.action.SEND -t $type " +
                "--eu android.intent.extra.STREAM $uri",
        )

    private val question get() = text(R.string.send_ask_title, "Test PC")

    private suspend fun assertAsked(name: String) {
        assertShown(question)
        assertShown(name)
    }

    private suspend fun assertNothingWent() {
        delay(2_000)
        assertTrue(NodeRunner.transfers.value.isEmpty())
        assertTrue(other.fileEvents.tryReceive().isFailure)
        assertTrue(other.images.tryReceive().isFailure)
    }

    private suspend fun cancel() {
        tap(text(R.string.action_cancel))
        await("the question gone") { !shown(question) }
        assertNothingWent()
    }

    private suspend fun accept(name: String) {
        tap(text(R.string.action_send))
        val sent = over()
        assertEquals(emptyList<FileFailure>(), failures(sent))
        assertEquals(listOf(name), sent.names)
    }

    /** SR5-01: any app can name our items; we could read them without its help. */
    @Test
    fun ourMediaStoreItemsAreAskedAboutInEveryForm() = runBlocking {
        val uri = item("$run ours.txt", "ours")
        val id = uri.lastPathSegment
        try {
            for (form in listOf(
                "$uri",
                "content://media/external/file/$id",
                "content://media/external/downloads/$id",
                "content://0@media/external_primary/file/$id",
            )) {
                named(form)
                assertAsked("$run ours.txt")
                assertNothingWent()
                cancel()
            }
            named(uri)
            assertAsked("$run ours.txt")
            shot("ask-file")
            accept("$run ours.txt")
            assertEquals("ours", arrived("$run ours.txt"))
        } finally {
            removeItems(uri)
        }
    }

    @Test
    fun theQuestionStaysThroughRotationAndANewWindow() = runBlocking {
        val uri = item("$run turned.txt", "ours")
        try {
            named(uri)
            assertAsked("$run turned.txt")
            instrumentation.uiAutomation.setRotation(UiAutomation.ROTATION_FREEZE_90)
            idle()
            assertAsked("$run turned.txt")
            // Not among the configChanges: the window is made anew.
            shell("settings put system font_scale 1.3")
            delay(2_000)
            assertAsked("$run turned.txt")
            assertNothingWent()
            accept("$run turned.txt")
        } finally {
            shell("settings put system font_scale 1.0")
            instrumentation.uiAutomation.setRotation(UiAutomation.ROTATION_FREEZE_0)
            instrumentation.uiAutomation.setRotation(UiAutomation.ROTATION_UNFREEZE)
            removeItems(uri)
        }
    }

    /** As a tap arrives when another app's window lies over ours. */
    private suspend fun touch(button: String, flags: Int) {
        val bounds = Rect().also { find(button).getBoundsInScreen(it) }
        // The dialog's window, once it has the focus.
        await("the focus") { WindowInspector.getGlobalWindowViews().any { it.hasWindowFocus() } }
        onMain {
            val root = WindowInspector.getGlobalWindowViews().single { it.hasWindowFocus() }
            val origin = IntArray(2).also(root::getLocationOnScreen)
            val pointer = MotionEvent.PointerProperties().apply {
                toolType = MotionEvent.TOOL_TYPE_FINGER
            }
            val at = MotionEvent.PointerCoords().apply {
                x = (bounds.centerX() - origin[0]).toFloat()
                y = (bounds.centerY() - origin[1]).toFloat()
            }
            val down = SystemClock.uptimeMillis()
            for (action in listOf(MotionEvent.ACTION_DOWN, MotionEvent.ACTION_UP)) {
                val event = MotionEvent.obtain(
                    down, SystemClock.uptimeMillis(), action, 1, arrayOf(pointer), arrayOf(at),
                    0, 0, 1f, 1f, 0, 0, InputDevice.SOURCE_TOUCHSCREEN, flags,
                )
                root.dispatchTouchEvent(event)
                event.recycle()
            }
        }
    }

    /** Nothing goes by a covered tap on [button]; the same tap, not covered, does answer. */
    private suspend fun assertCoveredTapIgnored(button: String, name: String) {
        assertShown(name)
        touch(button, MotionEvent.FLAG_WINDOW_IS_OBSCURED)
        assertNothingWent()
        assertShown(name)
        touch(button, 0)
        assertEquals(listOf(name), over().names)
    }

    @Test
    fun aCoveredQuestionTakesNoAnswer() = runBlocking {
        val uri = item("$run covered.txt", "ours")
        try {
            named(uri)
            assertCoveredTapIgnored(text(R.string.action_send), "$run covered.txt")
        } finally {
            removeItems(uri)
        }
    }

    @Test
    fun aCoveredListOfDevicesTakesNoAnswer() = runBlocking {
        val uri = item("$run rows.txt", "ours")
        val second = OtherDevice.start(name = "Second PC")
        try {
            pairWith(second)
            awaitConnected()
            named(uri)
            assertShown("Second PC")
            shot("ask-devices")
            assertCoveredTapIgnored("Test PC", "$run rows.txt")
            assertTrue(second.fileEvents.tryReceive().isFailure)
        } finally {
            val id = second.id
            second.close()
            onMain { NodeRunner.unpair(id) }
            await("one peer") { NodeRunner.peers.value.size == 1 }
            removeItems(uri)
        }
    }

    /**
     * The clipboard is the other way to one of our files. Android 16 does not let another app
     * name it there; Android 11 does, so there the user is asked.
     */
    @Test
    fun anotherAppCannotHaveAReceivedFileSentByTheClipboard() = runBlocking {
        other.sendFiles(me, MadeUp("$run got.png", 10))
        over()
        val items = MediaStore.Downloads.getContentUri(MediaStore.VOLUME_EXTERNAL_PRIMARY)
        val id = context.contentResolver.query(
            items,
            arrayOf(MediaStore.MediaColumns._ID),
            "${MediaStore.MediaColumns.DISPLAY_NAME}=?",
            arrayOf("$run got.png"),
            null,
        )!!.use {
            assertTrue(it.moveToFirst())
            it.getString(0)
        }
        // A real picture, so that it would go.
        val png = io.github.mrgryzon.nibble.helper.ImageProvider.bytes("png")
        context.contentResolver.openOutputStream(Uri.parse("$items/$id"), "wt")!!.use { it.write(png) }
        val main = openMain()
        val copier = "${instrumentation.context.packageName}/io.github.mrgryzon.nibble.helper.CopyActivity"
        shell("am start -W -n $copier --es text before$run")
        suspend fun clip() = readClipboard()?.getItemAt(0)?.text?.toString()
        withTimeout(WAIT) { while (clip() != "before$run") delay(100) }
        shell("logcat -c")
        try {
            assertOurUriCannotBeSent(main, copier, "$items/$id", png)
        } finally {
            // Our URI must not stay on the clipboard for the tests that follow.
            shell("am start -W -n $copier --es text after$run")
        }
    }

    private suspend fun assertOurUriCannotBeSent(main: Activity, copier: String, item: String, png: ByteArray) {
        suspend fun clip() = readClipboard()?.getItemAt(0)?.text?.toString()
        shell("am start -W -n $copier --es uri $item --ez raw true")
        if (Build.VERSION.SDK_INT >= 36) {
            withTimeout(WAIT) { while ("copy refused" !in shell("logcat -d -s NibbleTest:I")) delay(200) }
            assertEquals("before$run", clip())
            return
        }
        // Our window has the focus again: what a newly opened app would send is asked about.
        assertAsked("$run got.png")
        assertNothingWent()
        cancel()
        // The tile and the notification's button.
        suspend fun sendClipboard() = onMain { context.startActivity(sendClipboardIntent(context)) }
        sendClipboard()
        assertAsked("$run got.png")
        assertNothingWent()
        cancel()
        // Automatic sending cannot ask, and leaves it: a new copy, with our window gone.
        onMain { main.finish() }
        await("the window gone") { main.isDestroyed }
        val read = AutoReadActivity.created
        shell("am start -W -n $copier --es uri $item --ez raw true")
        onMain { context.startActivity(autoReadIntent(context, false)) }
        await("read") { AutoReadActivity.created > read && AutoReadActivity.count == 0 }
        assertNothingWent()
        sendClipboard()
        assertAsked("$run got.png")
        tap(text(R.string.action_send))
        val received = withTimeout(LONG_WAIT) { other.images.receive() }
        assertTrue(received.data.contentEquals(png))
    }

    /** One of ours among several is enough. */
    @Test
    fun aShareWithOneOfOursInItIsAskedAbout() = runBlocking {
        val uri = item("$run mixed.txt", "ours")
        try {
            share("content://io.github.mrgryzon.nibble.test.open/jpeg", "$uri", bare = true)
            assertAsked("$run mixed.txt")
            assertShown(text(R.string.files_more_lines, 1))
            assertNothingWent()
            tap(text(R.string.action_send))
            assertEquals(listOf("jpeg", "$run mixed.txt"), over().names)
        } finally {
            removeItems(uri)
        }
    }

    /** Another app's item that it hands over with the right to read it stays one tap. */
    @Test
    fun anotherAppsMediaStoreItemIsSentAtOnce() = runBlocking {
        val name = "$run-theirs.txt"
        startSharer("--es own $name")
        try {
            val sent = over()
            assertEquals(emptyList<FileFailure>(), failures(sent))
            assertEquals(listOf(name), sent.names)
        } finally {
            sh("rm \"$SHARED/Download/$name\"")
        }
    }

    /** The folders the user gave us, through the system's storage provider. */
    @Test
    fun documentsOfAFolderOfOursAreAskedAbout() = runBlocking {
        val tree = pickFolder("asked$run")
        try {
            sh("echo secret > $SHARED/Documents/asked$run/s.txt")
            val id = "primary:Documents/asked$run/s.txt"
            for (form in listOf(
                DocumentsContract.buildDocumentUriUsingTree(tree, id),
                // Another spelling of the folder in the document ID.
                DocumentsContract.buildDocumentUriUsingTree(tree, "primary:documents/ASKED$run/s.txt"),
                DocumentsContract.buildDocumentUri(STORAGE_PROVIDER, id),
            )) {
                named(form)
                assertShown(question)
                assertNothingWent()
                cancel()
            }
            named(DocumentsContract.buildDocumentUriUsingTree(tree, id))
            assertAsked("s.txt")
            accept("s.txt")
        } finally {
            context.contentResolver.releasePersistableUriPermission(
                tree,
                Intent.FLAG_GRANT_READ_URI_PERMISSION or Intent.FLAG_GRANT_WRITE_URI_PERMISSION,
            )
            sh("rm -r $SHARED/Documents/asked$run")
        }
    }

    /** The same for a picture that would go to the clipboards. */
    @Test
    fun aPictureOfOursIsAskedAboutBeforeItGoesToTheClipboard() = runBlocking {
        val values = ContentValues().apply {
            put(MediaStore.MediaColumns.DISPLAY_NAME, "$run ours.png")
            put(MediaStore.MediaColumns.RELATIVE_PATH, "Download/$run/")
        }
        val uri = context.contentResolver.insert(
            MediaStore.Downloads.getContentUri(MediaStore.VOLUME_EXTERNAL_PRIMARY),
            values,
        )!!
        val png = io.github.mrgryzon.nibble.helper.ImageProvider.bytes("png")
        context.contentResolver.openOutputStream(uri, "wt")!!.use { it.write(png) }
        try {
            named(uri, "SendTextActivity", "image/png")
            assertAsked("$run ours.png")
            assertNothingWent()
            cancel()

            named(uri, "SendTextActivity", "image/png")
            assertAsked("$run ours.png")
            shot("ask-clipboard")
            // Made anew, and longer than the window gives itself to send.
            shell("settings put system font_scale 1.3")
            delay(20_000)
            assertAsked("$run ours.png")
            assertNothingWent()
            tap(text(R.string.action_send))
            val received = withTimeout(LONG_WAIT) { other.images.receive() }
            assertTrue(received.data.contentEquals(png))
        } finally {
            shell("settings put system font_scale 1.0")
            removeItems(uri)
        }
    }

    private suspend fun shot(name: String) {
        idle()
        delay(500)
        val picture = instrumentation.uiAutomation.takeScreenshot()
        val dir = File(context.getExternalFilesDir(null), "shots").apply { mkdirs() }
        File(dir, "$name.png").outputStream().use {
            picture.compress(Bitmap.CompressFormat.PNG, 90, it)
        }
    }
}

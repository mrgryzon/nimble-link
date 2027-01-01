// SPDX-License-Identifier: GPL-3.0-or-later
package io.github.mrgryzon.nibble

import android.app.Activity
import android.app.Instrumentation.ActivityResult
import android.content.Intent
import android.content.IntentFilter
import android.graphics.Bitmap
import android.net.Uri
import android.os.Bundle
import android.os.Looper
import android.os.Parcel
import android.os.Process
import android.os.SystemClock
import android.provider.DocumentsContract
import android.view.KeyEvent
import androidx.test.runner.lifecycle.ActivityLifecycleMonitorRegistry
import androidx.test.runner.lifecycle.Stage
import io.github.mrgryzon.nibble.core.ffi.BrowseFailure
import io.github.mrgryzon.nibble.core.ffi.BrowseResult
import io.github.mrgryzon.nibble.core.ffi.CopyFile
import io.github.mrgryzon.nibble.core.ffi.FileEvent
import io.github.mrgryzon.nibble.core.ffi.FilePhase
import io.github.mrgryzon.nibble.core.ffi.ListingEntry
import io.github.mrgryzon.nibble.core.ffi.PeerGrantsChange
import io.github.mrgryzon.nibble.core.ffi.PeerState
import io.github.mrgryzon.nibble.core.ffi.ShareException
import io.github.mrgryzon.nibble.core.ffi.StorageException
import java.io.File
import java.util.UUID
import java.util.concurrent.CountDownLatch
import kotlin.math.abs
import kotlin.time.Duration.Companion.minutes
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.delay
import kotlinx.coroutines.runBlocking
import kotlinx.coroutines.withContext
import kotlinx.coroutines.withTimeout
import org.junit.After
import org.junit.AfterClass
import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertNull
import org.junit.Assert.assertThrows
import org.junit.Assert.assertTrue
import org.junit.Before
import org.junit.Test

private val READ = Intent.FLAG_GRANT_READ_URI_PERMISSION
private val WRITE = Intent.FLAG_GRANT_WRITE_URI_PERMISSION

private fun listed(result: BrowseResult): BrowseResult.Listed {
    assertTrue("not listed: $result", result is BrowseResult.Listed)
    return result as BrowseResult.Listed
}

private val NOT_AVAILABLE = BrowseResult.Failed(BrowseFailure.NOT_AVAILABLE)

/** "r", "rw" or null: the lasting permission for [tree]. */
private fun permission(tree: Uri): String? =
    context.contentResolver.persistedUriPermissions.find { it.uri == tree }?.let {
        (if (it.isReadPermission) "r" else "") + (if (it.isWritePermission) "w" else "")
    }

/** Shared folders in both directions between the app and a second node. One pairing serves all. */
class BrowseTest {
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
    private val folder = "nibble-$run"
    private val path = "$SHARED/Documents/$folder"
    private val theirs get() = File(context.cacheDir, "other-shared")
    private val me get() = NodeRunner.node!!.identity().deviceId
    private var activity: Activity? = null

    @Before
    fun setUp() = runBlocking {
        requireLocalNetwork()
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
        unshareAll()
        other.unshareAll()
        other.shares.hold = null
        other.mayBrowse(me, false)
        mayBrowse(false)
        theirs.deleteRecursively()
        theirs.mkdirs()
        while (other.fileEvents.tryReceive().isSuccess) Unit
        onMain { NodeRunner.dismissOutcome() }
    }

    @After
    fun tearDown(): Unit = runBlocking {
        other.shares.hold?.countDown()
        activity?.let { opened -> onMain { opened.finish() } }
        activity = null
        shell("cmd uimode night no")
        shell("settings put system user_rotation 0")
        onMain { NodeRunner.transfers.value.forEach { NodeRunner.cancelFiles(it.id) } }
        await("no transfer left") { NodeRunner.transfers.value.isEmpty() }
        unshareAll()
        withContext(Dispatchers.Main) { NodeRunner.setFolder(context, null) }
        sh("rm -rf $path $path-two")
        names(RECEIVED).filter { run in it }.forEach { sh("rm \"$RECEIVED/$it\"") }
        theirs.deleteRecursively()
    }

    private suspend fun unshareAll() {
        NodeRunner.shared.value.orEmpty().forEach {
            withContext(Dispatchers.Main) { NodeRunner.unshareFolder(context, it.id) }
        }
        await("nothing shared") { NodeRunner.shared.value?.isEmpty() == true }
    }

    private suspend fun awaitConnected() {
        await("connected") {
            NodeRunner.peers.value.any { it.id == other.id && it.state == PeerState.CONNECTED } &&
                other.peers.value.any { it.state == PeerState.CONNECTED }
        }
    }

    /** May the other device look into ours? Waits until it knows. */
    private suspend fun mayBrowse(on: Boolean) {
        onMain { NodeRunner.changeGrants(other.id, PeerGrantsChange(browse = on)) }
        await("the grant") {
            NodeRunner.peers.value.any { it.id == other.id && it.browse == on } &&
                other.peers.value.any { it.mayBrowse == on }
        }
    }

    /** May we look into its? */
    private suspend fun letUsLook(on: Boolean = true) {
        other.mayBrowse(me, on)
        await("the other grant") { NodeRunner.peers.value.any { it.id == other.id && it.mayBrowse == on } }
    }

    private fun write(name: String, text: String = "x", base: String = path) {
        sh("mkdir -p \"$(dirname \"$base/$name\")\"; printf '%s' '$text' > \"$base/$name\"")
    }

    /** A tree the user picked in the system's picker, with some files in it. */
    private suspend fun fixture(): Uri {
        val tree = pickFolder(folder)
        write("a.txt", "first")
        write("sub/b.txt", "second")
        write("sub/deeper/c.txt", "third")
        write(".hidden.txt")
        write(".secret/s.txt", "secret")
        write("sub/.secret/s.txt", "secret")
        write(".pending-1893456000-p.txt")
        write(".nibble-0123456789abcdef0123456789abcdef-0.part")
        return tree
    }

    private suspend fun shareMine(tree: Uri): UInt {
        assertNull(withContext(Dispatchers.Main) { NodeRunner.shareFolder(context, tree) })
        return NodeRunner.shared.value!!.last().id
    }

    private fun namesOf(entries: List<ListingEntry>) = entries.map { it.name }

    private suspend fun over() = withTimeout(2.minutes) {
        var found: FileEvent.Ended? = null
        while (found == null) found = other.fileEvents.receive() as? FileEvent.Ended
        found.transfer
    }

    // ----- the phone shares -----

    @Test
    fun aSharedFolderIsListedAndCopiedFrom() = runBlocking {
        val tree = fixture()
        val id = shareMine(tree)
        // The folder picker gave read and write; only reading is kept.
        assertEquals("r", permission(tree))

        // Off for each device until turned on.
        assertEquals(
            BrowseResult.Failed(BrowseFailure.NOT_SHARED),
            other.browse(me, id),
        )
        mayBrowse(true)
        val top = listed(other.browse(me, 0u))
        assertEquals(listOf(folder), namesOf(top.entries))
        assertEquals(id, top.entries.single().id)
        val inside = listed(other.browse(me, id))
        assertEquals(listOf("sub", "a.txt"), namesOf(inside.entries))
        assertEquals(5uL, inside.entries[1].size)
        assertTrue(inside.entries[1].modifiedMs > 0)
        assertEquals(listOf("deeper", "b.txt"), namesOf(listed(other.browse(me, id, "sub")).entries))

        // Only by the exact names that are listed, and never what is hidden.
        for (bad in listOf(
            listOf(".secret"), listOf("sub", ".secret"), listOf("SUB"), listOf("sub."),
            listOf("sub "), listOf("a.txt"), listOf(".."), listOf("."), listOf("sub/deeper"),
            listOf("sub", ".."), listOf("nothing"), listOf("primary:Documents"),
            // Characters that a case-folding file system takes for nothing.
            listOf("\u00ad.secret"), listOf(".\u200bsecret"), listOf("\u200b.secret"),
        )) {
            assertEquals("$bad", NOT_AVAILABLE, other.browse(me, id, *bad.toTypedArray()))
        }

        other.copyFiles(me, id, listOf("sub"), CopyFile("b.txt", 6u))
        assertTrue((over().phase as FilePhase.Ended).failed.isEmpty())
        assertEquals("second", File(other.disk.dir, "b.txt").readText())
        for (bad in listOf(CopyFile("B.TXT", 6u), CopyFile("deeper", 0u), CopyFile("gone", 1u))) {
            other.copyFiles(me, id, listOf("sub"), bad)
            assertEquals(bad.name, 1, (over().phase as FilePhase.Ended).failed.size)
        }
        Unit
    }

    /** The provider's side, without the core's checks in front of it. */
    @Test
    fun nothingButThePickedFolderIsOpened() = runBlocking {
        val tree = fixture()
        val trees = SharedTrees(context)
        val location = tree.toString()
        assertEquals(folder, trees.resolve(location).name)
        assertTrue(trees.available(location))
        for (bad in listOf(
            listOf(".secret"), listOf(".."), listOf("sub", "..", ".."), listOf("sub/deeper"),
            listOf("SUB"), listOf("a.txt"), listOf(""), listOf("\u00ad.secret"),
            listOf("s\u00adub"),
        )) {
            assertThrows("$bad", StorageException::class.java) { trees.list(location, bad) }
        }
        for (bad in listOf(
            listOf(".hidden.txt"), listOf("sub"), listOf("A.TXT"), listOf("sub/b.txt"),
            listOf("..", folder, "a.txt"), emptyList(),
        )) {
            assertThrows("$bad", StorageException::class.java) { trees.`open`(location, bad) }
        }
        // The same after a listing has been remembered, and what has gone is gone.
        val reader = trees.list(location, listOf("sub"))
        while (reader.nextBlock() != null) Unit
        reader.release()
        assertThrows(StorageException::class.java) { trees.`open`(location, listOf("sub", "B.txt")) }
        trees.`open`(location, listOf("sub", "b.txt")).release()
        sh("rm $path/sub/b.txt")
        assertThrows(StorageException::class.java) { trees.`open`(location, listOf("sub", "b.txt")) }
        val file = trees.`open`(location, listOf("sub", "deeper", "c.txt"))
        assertEquals("third", file.readAt(0u, 100u).decodeToString())
        file.release()

        // A link out of the folder and one to a hidden folder in it, where the disk takes them.
        sh("ln -s $SHARED/Download $path/out; ln -s $path/.secret $path/in")
        val links = names(path).filter { it == "out" || it == "in" }
        measured("symbolic links that could be made in shared storage: $links")
        for (link in links) {
            assertThrows(link, StorageException::class.java) { trees.list(location, listOf(link)) }
        }

        val hidden = "content://$STORAGE_PROVIDER/tree/primary%3ADocuments%2F.x"
        assertThrows(ShareException.Hidden::class.java) { trees.resolve(hidden) }
        assertThrows(ShareException.Root::class.java) {
            trees.resolve("content://$STORAGE_PROVIDER/tree/primary%3A")
        }
        assertThrows(ShareException.Unsupported::class.java) {
            trees.resolve("content://io.github.mrgryzon.nibble.test.images/tree/x")
        }
        // Never granted.
        val ungranted = "content://$STORAGE_PROVIDER/tree/primary%3ADocuments"
        assertThrows(ShareException.Missing::class.java) { trees.resolve(ungranted) }
        assertThrows(StorageException.Denied::class.java) { trees.list(ungranted, emptyList()) }
        Unit
    }

    /** What the system's picker refuses by itself. */
    @Test
    fun thePickerRefusesTheWholeStorageAndDownload() = runBlocking {
        for (document in listOf("primary:", "primary:Download", "primary:Android")) {
            val intent = Intent(Intent.ACTION_OPEN_DOCUMENT_TREE)
                .putExtra(
                    DocumentsContract.EXTRA_INITIAL_URI,
                    DocumentsContract.buildDocumentUri(STORAGE_PROVIDER, document),
                )
                .addFlags(Intent.FLAG_ACTIVITY_NEW_TASK)
            val main = openMain()
            onMain { main.startActivity(intent) }
            await("the picker") {
                "documentsui" in shell("dumpsys activity activities | grep -E topResumedActivity")
            }
            delay(1500)
            idle()
            val offered = (shown("Use this folder") && enabled("Use this folder")) ||
                (shown("USE THIS FOLDER") && enabled("USE THIS FOLDER"))
            measured("picker at $document offers it: $offered")
            shot("picker-${document.substringAfter(':').ifEmpty { "root" }}", dark = false)
            assertFalse(document, offered)
            shell("input keyevent KEYCODE_BACK")
            shell("am force-stop com.google.android.documentsui")
            onMain { main.finish() }
        }
    }

    @Test
    fun fiveThousandFiles() = runBlocking {
        val tree = pickFolder(folder)
        sh("cd $path && i=0; while [ \$i -lt 5000 ]; do echo \$i > f\$i.txt; i=\$((i+1)); done")
        val id = shareMine(tree)
        mayBrowse(true)
        var started = SystemClock.elapsedRealtime()
        val all = listed(other.browse(me, id))
        measured("listed 5000 files in ${SystemClock.elapsedRealtime() - started} ms")
        assertEquals(5000, all.entries.size)
        assertFalse(all.more)
        started = SystemClock.elapsedRealtime()
        val some = (4990..4999).map { CopyFile("f$it.txt", "$it\n".length.toULong()) }
        other.copyFiles(me, id, emptyList(), *some.toTypedArray())
        assertTrue((over().phase as FilePhase.Ended).failed.isEmpty())
        measured("copied 10 of 5000 files in ${SystemClock.elapsedRealtime() - started} ms")
    }

    @Test
    fun longAndStrangeNames() = runBlocking {
        val tree = pickFolder(folder)
        val long = "x".repeat(251) + ".txt"
        val wide = "ü".repeat(120) + ".pdf"
        write(long, "long")
        write(wide)
        write("a b'c ö.txt")
        sh("echo x > '$path/back\\slash'")
        // With a character that turns text around, and a line break.
        sh("touch \"$path/\$(printf 'a\\342\\200\\256fdp.exe')\"; touch \"$path/\$(printf 'two\\nlines')\"")
        val id = shareMine(tree)
        mayBrowse(true)
        val all = listed(other.browse(me, id))
        measured("strange names: ${all.entries.size} listed, ${all.leftOut} left out")
        val stored = names(path)
        measured("on disk: ${stored.size}, turned ${stored.any { '\u202e' in it }}, split ${"lines" in stored}")
        assertEquals(stored.size, all.entries.size + all.leftOut.toInt())
        assertTrue(all.entries.none { '\\' in it.name })
        assertTrue(namesOf(all.entries).containsAll(listOf(long, wide, "a b'c ö.txt")))
        assertTrue(all.entries.none { '\u202e' in it.name || '\n' in it.name })
        other.copyFiles(me, id, emptyList(), CopyFile(long, 4u))
        assertTrue((over().phase as FilePhase.Ended).failed.isEmpty())
        assertEquals("long", other.disk.dir.listFiles()!!.single { it.name.startsWith("xxx") }.readText())
    }

    @Test
    fun switchedOffWhileItLooksAndCopies() = runBlocking {
        val tree = pickFolder(folder)
        sh("dd if=/dev/zero of=$path/big.bin bs=1048576 count=200 2>/dev/null")
        val id = shareMine(tree)
        mayBrowse(true)
        listed(other.browse(me, id))
        other.copyFiles(me, id, emptyList(), CopyFile("big.bin", 200uL shl 20))
        delay(300)
        mayBrowse(false)
        assertEquals(1, (over().phase as FilePhase.Ended).failed.size)
        assertFalse(File(other.disk.dir, "big.bin").exists())
        assertEquals(BrowseResult.Failed(BrowseFailure.NOT_SHARED), other.browse(me, id))
        mayBrowse(true)
        withContext(Dispatchers.Main) { NodeRunner.unshareFolder(context, id) }
        assertEquals(NOT_AVAILABLE, other.browse(me, id))
        assertTrue(listed(other.browse(me, 0u)).entries.isEmpty())
    }

    @Test
    fun aRevokedOrDeletedFolderIsNotAvailable() = runBlocking {
        val tree = fixture()
        val id = shareMine(tree)
        mayBrowse(true)
        listed(other.browse(me, id))
        context.contentResolver.releasePersistableUriPermission(tree, READ)
        assertEquals(NOT_AVAILABLE, other.browse(me, id))
        other.copyFiles(me, id, emptyList(), CopyFile("a.txt", 5u))
        assertEquals(1, (over().phase as FilePhase.Ended).failed.size)

        activity = openMain()
        tap(text(R.string.shared_folders))
        assertShown(folder)
        assertShown(text(R.string.browse_not_available_title))
        shot("shared-revoked")
        tap(text(R.string.action_remove))
        await("removed") { NodeRunner.shared.value?.isEmpty() == true }

        closeApp()
        val again = shareMine(pickFolder(folder))
        listed(other.browse(me, again))
        sh("mv $path $path-two")
        assertEquals(NOT_AVAILABLE, other.browse(me, again))
        assertFalse(SharedTrees(context).available(NodeRunner.shared.value!!.single().location))
    }

    /** One folder in both roles, in both orders: each keeps what it needs and no more. */
    @Test
    fun theTwoRolesOfAFolderKeepTheirPermissions() = runBlocking {
        val tree = pickFolder(folder)
        write("a.txt")
        suspend fun receiveInto(to: Uri?) =
            assertTrue(withContext(Dispatchers.Main) { NodeRunner.setFolder(context, to) })

        // Shared first, then also for received files.
        var id = shareMine(tree)
        assertEquals("r", permission(tree))
        receiveInto(tree)
        assertEquals("rw", permission(tree))
        withContext(Dispatchers.Main) { NodeRunner.unshareFolder(context, id) }
        assertEquals("rw", permission(tree))
        receiveInto(null)
        assertNull(permission(tree))

        // The other way round.
        pickFolder(folder)
        receiveInto(tree)
        id = shareMine(tree)
        assertEquals("rw", permission(tree))
        receiveInto(null)
        assertEquals("r", permission(tree))
        mayBrowse(true)
        assertEquals(listOf("a.txt"), namesOf(listed(other.browse(me, id)).entries))
        withContext(Dispatchers.Main) { NodeRunner.unshareFolder(context, id) }
        assertNull(permission(tree))

        // Another folder for received files leaves the shared one alone.
        id = shareMine(pickFolder(folder))
        val two = pickFolder("$folder-two")
        sh("mkdir -p $path-two")
        receiveInto(two)
        assertEquals("r", permission(tree))
        assertEquals("rw", permission(two))
        listed(other.browse(me, id))
        // Twice is refused, and takes nothing away.
        assertEquals(ShareProblem.ALREADY, withContext(Dispatchers.Main) { NodeRunner.shareFolder(context, tree) })
        assertEquals("r", permission(tree))
        receiveInto(null)
        assertNull(permission(two))
    }

    @Test
    fun addingAFolderAndAllowingADevice() = runBlocking {
        activity = openMain()
        tap("Test PC")
        assertShown(text(R.string.browse))
        assertShown(text(R.string.may_browse))
        tap(text(R.string.may_browse))
        await("allowed") { NodeRunner.peers.value.single().browse }
        assertShown(text(R.string.shared_none))
        shot("device-nothing-shared")
        tap(text(R.string.action_share_a_folder))
        assertShown(text(R.string.shared_what))
        assertShown(text(R.string.shared_none))
        shot("shared-none")
        closeApp()
        val tree = pickFolder(folder)
        // Picking finished our window; the button is used with the picker's answer given.
        activity = openMain()
        tap(text(R.string.shared_folders))
        val monitor = instrumentation.addMonitor(
            IntentFilter(Intent.ACTION_OPEN_DOCUMENT_TREE),
            ActivityResult(Activity.RESULT_OK, Intent().setData(tree)),
            true,
        )
        try {
            tap(text(R.string.action_add_folder))
            await("shared") { NodeRunner.shared.value?.size == 1 }
            assertShown(folder)
            assertShown("Documents/$folder")
            assertFalse(shown(text(R.string.browse_not_available_title)))
            shot("shared-one")
            tap(text(R.string.action_add_folder))
            assertShown(text(R.string.share_already))
            shot("shared-already")
        } finally {
            instrumentation.removeMonitor(monitor)
        }
        assertTrue(described(text(R.string.shared_stop, folder)))
        tap(text(R.string.action_remove))
        assertShown(text(R.string.shared_none))
        assertNull(permission(tree))
    }

    // ----- the phone looks -----

    /** Before [pickFolder], which opens a window of its own. */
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

    private suspend fun openBrowser() {
        activity = openMain()
        tap("Test PC")
        tap(text(R.string.browse))
    }

    @Test
    fun browsingAndCopyingFromTheOtherDevice() = runBlocking {
        val top = File(theirs, "Holiday").apply { mkdirs() }
        File(top, "Beach").mkdirs()
        File(top, "empty").mkdirs()
        File(top, DirShares.HUGE).mkdirs()
        File(top, "$run one.txt").writeText("one")
        File(top, "$run two.txt").writeText("two!")
        File(top, "Beach/$run a very long name of a picture taken on the first day of the holiday.jpg")
            .writeText("jpg")
        File(top, "a\u202efdp.exe").writeText("no")
        File(top, ".hidden").writeText("no")

        activity = openMain()
        tap("Test PC")
        assertShown(text(R.string.browse_not_shared, "Test PC"))
        shot("device-not-allowed")
        letUsLook()
        tap(text(R.string.browse))
        assertShown(text(R.string.shared_none))
        shot("browse-none")
        back()
        other.share(top)

        other.shares.hold = null
        tap(text(R.string.browse))
        assertShown("Holiday")
        shot("browse-top")
        tap("Holiday")
        assertShown("$run one.txt")
        assertShown("1 item has a name that cannot be shown.")
        assertFalse(shown(".hidden"))
        shot("browse-folder")

        // Choose, turn the phone, and it is all still there.
        delay(700)
        val unticked = boxOf("$run one.txt")
        tap("$run one.txt")
        tap("$run two.txt")
        assertShown(text(R.string.browse_selected, 2))
        assertEquals(2, ticked())
        delay(700)
        assertFalse("not drawn as ticked", boxOf("$run one.txt").looksLike(unticked))
        shot("browse-selected")
        shell("settings put system accelerometer_rotation 0")
        shell("settings put system user_rotation 1")
        delay(1500)
        assertShown("Holiday")
        assertShown(text(R.string.browse_selected, 2))
        shot("browse-landscape", dark = false)
        shell("settings put system user_rotation 0")
        delay(1500)

        // No name goes into saved state.
        val saved = Bundle()
        val current = resumed()
        onMain { instrumentation.callActivityOnSaveInstanceState(current, saved) }
        val parcel = Parcel.obtain()
        parcel.writeBundle(saved)
        val bytes = parcel.marshall()
        parcel.recycle()
        for (charset in listOf(Charsets.UTF_8, Charsets.UTF_16LE)) {
            val state = String(bytes, charset)
            for (name in listOf(run, "Holiday", "Beach")) assertFalse(name, name in state)
        }

        tap(text(R.string.action_copy_here))
        await("the files") { NodeRunner.outcome.value?.saved?.size == 2 }
        assertEquals("one", content(RECEIVED, "$run one.txt"))
        assertEquals("two!", content(RECEIVED, "$run two.txt"))
        assertShown(text(R.string.browse_selected, 0))
        assertShown("2 files received from Test PC")
        assertEquals(0, ticked())
        // And as drawn: what TalkBack reads does not show a box that was not drawn anew.
        delay(1500)
        assertTrue("still drawn as ticked", boxOf("$run one.txt").looksLike(unticked))
        shot("browse-copied")
        tap(text(R.string.action_ok))

        tap("Beach")
        assertShown(text(R.string.action_copy_here))
        shot("browse-long-name")
        back()
        tap("empty")
        assertShown(text(R.string.browse_empty))
        shot("browse-empty")
        back()
        tap(DirShares.HUGE)
        assertShown(text(R.string.browse_more))
        shot("browse-more")
        back()

        // Back goes up, then to the device.
        back()
        assertShown("Holiday")
        back()
        assertShown(text(R.string.may_browse))
    }

    @Test
    fun whatGoesWrongWhileLooking() = runBlocking {
        val top = File(theirs, "Holiday").apply { mkdirs() }
        File(top, "Beach").mkdirs()
        File(top, "$run.txt").writeText("x")
        val id = other.share(top).id
        letUsLook()
        openBrowser()
        tap("Holiday")
        assertShown("Beach")

        // Loading, and then busy: the other device has three requests it cannot finish.
        val hold = CountDownLatch(1)
        other.shares.hold = hold
        tap("Beach")
        assertShown(text(R.string.browse_loading))
        shot("browse-loading")
        back()
        repeat(2) {
            await("up again") { !shown(text(R.string.browse_loading)) }
            tap("Beach")
            assertShown(text(R.string.browse_loading))
            back()
        }
        await("up again") { !shown(text(R.string.browse_loading)) }
        tap("Beach")
        assertShown(text(R.string.browse_busy_title, "Test PC"))
        shot("browse-busy")
        other.shares.hold = null
        hold.countDown()
        delay(500)
        tap(text(R.string.action_try_again))
        assertShown(text(R.string.browse_empty))
        back()

        letUsLook(false)
        assertShown(text(R.string.browse_not_shared_title))
        assertFalse(shown("Beach"))
        shot("browse-not-shared")
        letUsLook()
        assertShown("Beach")

        other.stop()
        await("offline") { NodeRunner.peers.value.none { it.state == PeerState.CONNECTED } }
        assertShown(text(R.string.browse_lost_title))
        shot("browse-lost")
        back()
        back()
        assertShown(text(R.string.browse_offline))
        shot("device-offline")
        other.open()
        awaitConnected()
        tap(text(R.string.browse))
        tap("Holiday")
        assertShown("Beach")

        other.unshare(id)
        tap("Beach")
        assertShown(text(R.string.browse_not_available_title))
        shot("browse-not-available")
        // Beach, Holiday, the list of shared folders, the device.
        back()
        back()
        back()
        assertShown(text(R.string.may_browse))

        // The names went to no log of ours.
        assertFalse(run in shell("logcat -d --pid=${Process.myPid()}"))
    }

    /** The activity in front: a rotation or the dark theme makes a new one. */
    private fun resumed(): Activity {
        var found: Activity? = null
        val look = Runnable {
            found = ActivityLifecycleMonitorRegistry.getInstance()
                .getActivitiesInStage(Stage.RESUMED).firstOrNull()
        }
        if (Looper.myLooper() == Looper.getMainLooper()) look.run() else instrumentation.runOnMainSync(look)
        activity = found ?: activity
        return activity!!
    }

    /** The picture of the check box in the row of [name]. */
    private suspend fun boxOf(name: String): Bitmap {
        val title = boundsOf(name)
        val screen = instrumentation.uiAutomation.takeScreenshot()
        val wide = (64 * context.resources.displayMetrics.density).toInt()
        return Bitmap.createBitmap(screen, screen.width - wide, title.top, wide, title.height())
    }

    /** The same to the eye: on API 30 a box drawn anew differs by a step or two of 255. */
    private fun Bitmap.looksLike(other: Bitmap): Boolean {
        if (width != other.width || height != other.height) return false
        fun Bitmap.pixels() = copy(Bitmap.Config.ARGB_8888, false)
            .let { IntArray(width * height).also { all -> it.getPixels(all, 0, width, 0, 0, width, height) } }
        val theirs = other.pixels()
        return pixels().withIndex().all { (i, pixel) ->
            listOf(0, 8, 16).all { abs((pixel shr it and 0xFF) - (theirs[i] shr it and 0xFF)) <= 8 }
        }
    }

    private suspend fun shot(name: String, dark: Boolean = true) {
        suspend fun take(file: String) {
            idle()
            delay(700)
            val picture = instrumentation.uiAutomation.takeScreenshot()
            val dir = File(context.getExternalFilesDir(null), "shots").apply { mkdirs() }
            File(dir, "$file.png").outputStream().use {
                picture.compress(Bitmap.CompressFormat.PNG, 90, it)
            }
        }
        take("$name-light")
        if (!dark) return
        shell("cmd uimode night yes")
        delay(800)
        take("$name-dark")
        shell("cmd uimode night no")
        delay(800)
        // The change of theme made a new window: keys go nowhere before it has the focus.
        if (activity != null) await("window focus") { resumed().hasWindowFocus() }
        idle()
    }
}

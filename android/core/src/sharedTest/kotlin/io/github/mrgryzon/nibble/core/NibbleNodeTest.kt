// SPDX-License-Identifier: GPL-3.0-or-later
package io.github.mrgryzon.nibble.core

import io.github.mrgryzon.nibble.core.ffi.AdvertisedInstance
import io.github.mrgryzon.nibble.core.ffi.CallbackException
import io.github.mrgryzon.nibble.core.ffi.ReceiveMode
import io.github.mrgryzon.nibble.core.ffi.SendMode
import io.github.mrgryzon.nibble.core.ffi.SharedRoot
import io.github.mrgryzon.nibble.core.ffi.ShareException
import io.github.mrgryzon.nibble.core.ffi.FolderSharing
import io.github.mrgryzon.nibble.core.ffi.FolderReader
import io.github.mrgryzon.nibble.core.ffi.FolderEntry
import io.github.mrgryzon.nibble.core.ffi.FolderBlock
import io.github.mrgryzon.nibble.core.ffi.BrowseResult
import io.github.mrgryzon.nibble.core.ffi.BrowseFailure
import io.github.mrgryzon.nibble.core.ffi.ClearClip
import io.github.mrgryzon.nibble.core.ffi.ClipSource
import io.github.mrgryzon.nibble.core.ffi.Content
import io.github.mrgryzon.nibble.core.ffi.CoreListener
import io.github.mrgryzon.nibble.core.ffi.CoreStatus
import io.github.mrgryzon.nibble.core.ffi.DeviceKind
import io.github.mrgryzon.nibble.core.ffi.DiagnosticEvent
import io.github.mrgryzon.nibble.core.ffi.DiscoveryEvent
import io.github.mrgryzon.nibble.core.ffi.FfiException
import io.github.mrgryzon.nibble.core.ffi.FileEvent
import io.github.mrgryzon.nibble.core.ffi.FileFailure
import io.github.mrgryzon.nibble.core.ffi.FileFolder
import io.github.mrgryzon.nibble.core.ffi.FileInfo
import io.github.mrgryzon.nibble.core.ffi.FilePhase
import io.github.mrgryzon.nibble.core.ffi.FileSource
import io.github.mrgryzon.nibble.core.ffi.FileStorage
import io.github.mrgryzon.nibble.core.ffi.FileTransfer
import io.github.mrgryzon.nibble.core.ffi.OpenFile
import io.github.mrgryzon.nibble.core.ffi.PartialFile
import io.github.mrgryzon.nibble.core.ffi.StorageException
import io.github.mrgryzon.nibble.core.ffi.ImageFormat
import io.github.mrgryzon.nibble.core.ffi.ListenPolicy
import io.github.mrgryzon.nibble.core.ffi.LocalClip
import io.github.mrgryzon.nibble.core.ffi.LocalInterface
import io.github.mrgryzon.nibble.core.ffi.LogLevel
import io.github.mrgryzon.nibble.core.ffi.NibbleConfig
import io.github.mrgryzon.nibble.core.ffi.NibbleCore
import io.github.mrgryzon.nibble.core.ffi.PairFailure
import io.github.mrgryzon.nibble.core.ffi.PairingAdvertisement
import io.github.mrgryzon.nibble.core.ffi.PairingUpdate
import io.github.mrgryzon.nibble.core.ffi.PeerGrants
import io.github.mrgryzon.nibble.core.ffi.PeerGrantsChange
import io.github.mrgryzon.nibble.core.ffi.PeerInfo
import io.github.mrgryzon.nibble.core.ffi.PeerState
import io.github.mrgryzon.nibble.core.ffi.PlatformHooks
import io.github.mrgryzon.nibble.core.ffi.RemoteClip
import io.github.mrgryzon.nibble.core.ffi.RemovalReason
import io.github.mrgryzon.nibble.core.ffi.SecretStore
import io.github.mrgryzon.nibble.core.ffi.Sensitivity
import io.github.mrgryzon.nibble.core.ffi.SubmitResult
import io.github.mrgryzon.nibble.core.ffi.WaitingClip
import io.github.mrgryzon.nibble.core.ffi.WindowEnd
import java.io.File
import java.util.concurrent.ConcurrentHashMap
import java.util.concurrent.CountDownLatch
import java.util.concurrent.TimeUnit
import java.util.concurrent.atomic.AtomicInteger
import kotlin.time.Duration.Companion.seconds
import kotlinx.coroutines.CoroutineScope
import kotlinx.coroutines.CoroutineStart
import kotlinx.coroutines.Job
import kotlinx.coroutines.async
import kotlinx.coroutines.cancelAndJoin
import kotlinx.coroutines.channels.Channel
import kotlinx.coroutines.delay
import kotlinx.coroutines.flow.first
import kotlinx.coroutines.launch
import kotlinx.coroutines.runBlocking
import kotlinx.coroutines.withTimeout
import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertThrows
import org.junit.Assert.assertTrue
import org.junit.Rule
import org.junit.Test
import org.junit.rules.TemporaryFolder

private val WAIT = 15.seconds

private class MemorySecrets : SecretStore {
    val values = ConcurrentHashMap<String, ByteArray>()

    override fun load(key: String): ByteArray? = values[key]

    override fun store(key: String, value: ByteArray) {
        values[key] = value
    }

    override fun delete(key: String) {
        values.remove(key)
    }
}

/** Files in memory. [fail]: what a write throws. */
private class MemoryStorage : FileStorage, FileFolder {
    val files = ConcurrentHashMap<String, ByteArray>()

    @Volatile
    var fail: (() -> Throwable)? = null

    override fun defaultFolder() = "memory"

    override fun openFolder(folder: String): FileFolder = this

    override fun create(partial: String): PartialFile {
        files[partial] = ByteArray(0)
        return Unfinished(partial)
    }

    override fun reopen(partial: String): PartialFile =
        if (files.containsKey(partial)) Unfinished(partial) else throw StorageException.Missing()

    override fun delete(partial: String) {
        files.remove(partial)
    }

    override fun freeSpace() = ULong.MAX_VALUE

    private inner class Unfinished(val partial: String) : PartialFile {
        override fun size() = files.getValue(partial).size.toULong()

        override fun readAt(offset: ULong, max: UInt) = part(files.getValue(partial), offset, max)

        override fun writeAt(offset: ULong, data: ByteArray) {
            fail?.let { throw it() }
            files[partial] = files.getValue(partial).copyOf(offset.toInt()) + data
        }

        override fun finish(name: String): String {
            files[name] = checkNotNull(files.remove(partial))
            return name
        }

        override fun release() = Unit
    }
}

private fun part(data: ByteArray, offset: ULong, max: UInt): ByteArray {
    val from = minOf(offset.toInt(), data.size)
    return data.copyOfRange(from, minOf(data.size, from + max.toInt()))
}

private class MemorySource(private val name: String, private val data: ByteArray) : FileSource, OpenFile {
    override fun open(): OpenFile = this

    override fun info() = FileInfo(name, data.size.toULong(), "1")

    override fun readAt(offset: ULong, max: UInt) = part(data, offset, max)

    override fun release() = Unit
}

/** One folder "top"; listing it waits while [hold]. [fail]: what a call throws. */
private class OneFolder : FolderSharing {
    @Volatile
    var fail: (() -> Throwable)? = null

    @Volatile
    var hold: CountDownLatch? = null
    val released = AtomicInteger()

    override fun resolve(folder: String): SharedRoot {
        fail?.let { throw it() }
        return SharedRoot(folder, "top")
    }

    override fun list(location: String, path: List<String>): FolderReader {
        fail?.let { throw it() }
        hold?.await(20, TimeUnit.SECONDS)
        return object : FolderReader {
            private var done = false

            override fun nextBlock(): FolderBlock? = if (done) {
                null
            } else {
                done = true
                FolderBlock(listOf(FolderEntry("private.txt", false, 3u, 0)), 0u)
            }

            override fun release() {
                released.incrementAndGet()
            }
        }
    }

    override fun `open`(location: String, path: List<String>): OpenFile =
        throw StorageException.Missing()
}

/** Every call throws what `fail` makes. */
private class ThrowingSecrets(private val fail: () -> Throwable) : SecretStore {
    override fun load(key: String): ByteArray? = throw fail()

    override fun store(key: String, value: ByteArray): Unit = throw fail()

    override fun delete(key: String): Unit = throw fail()
}

/** Loads nothing and cannot save: the identity must not be used unsaved. */
private class UnsavableSecrets(private val fail: () -> Throwable) : SecretStore {
    override fun load(key: String): ByteArray? = null

    override fun store(key: String, value: ByteArray): Unit = throw fail()

    override fun delete(key: String) = Unit
}

private class ThrowingHooks(
    private val bind: Boolean,
    private val fail: () -> Throwable,
) : PlatformHooks {
    override fun wantsBindSocket() = bind

    override fun bindSocket(fd: Int): Boolean = throw fail()

    override fun setDiscoveryAdvertisement(instance: AdvertisedInstance?): Unit = throw fail()

    override fun setDiscoveryBrowsing(on: Boolean): Unit = throw fail()

    override fun setPairingAdvertisement(advertisement: PairingAdvertisement?): Unit = throw fail()

    override fun setPairingBrowsing(on: Boolean): Unit = throw fail()

    override fun localInterfaces(): List<LocalInterface> = throw fail()
}

/** Binding fails while [fail]. */
private class FlakyBind : PlatformHooks by NoHooks {
    @Volatile
    var fail = false

    override fun wantsBindSocket() = true

    override fun bindSocket(fd: Int) = !fail
}

private val FAILURES: List<() -> Throwable> = listOf(
    { IllegalStateException("secret-in-exception") },
    { AssertionError("secret-in-error") },
    { CallbackException.Failed() },
)

/** A node with everything it emitted, collected from before [NibbleNode.start]. */
private class Peer(scope: CoroutineScope, val node: NibbleNode) {
    val events = Channel<NodeEvent>(Channel.UNLIMITED)
    val diagnostics = Channel<NodeDiagnostic>(Channel.UNLIMITED)
    private val jobs: List<Job> = listOf(
        scope.launch(start = CoroutineStart.UNDISPATCHED) { node.events.collect { events.send(it) } },
        scope.launch(start = CoroutineStart.UNDISPATCHED) {
            node.diagnostics.collect { diagnostics.send(it) }
        },
    )

    val id = node.identity().deviceId

    suspend fun start() {
        node.start()
        status<CoreStatus.Started>()
    }

    suspend inline fun <reified T : CoreStatus> status(): T =
        withTimeout(WAIT) { node.status.first { it is T } as T }

    suspend fun peers(predicate: (List<PeerInfo>) -> Boolean) {
        withTimeout(WAIT) { node.peers.first(predicate) }
    }

    suspend inline fun <reified T : NodeEvent> next(crossinline match: (T) -> Boolean = { true }): T =
        withTimeout(WAIT) {
            var found: T? = null
            while (found == null) found = (events.receive() as? T)?.takeIf(match)
            found
        }

    suspend inline fun <reified T : PairingUpdate> pairing(): T =
        next<NodeEvent.Pairing> { it.update is T }.update as T

    suspend fun close() {
        node.close()
        jobs.forEach { it.cancel() }
    }
}

private fun clip(text: String) = clip(Content.Text(text))

private fun clip(content: Content) = LocalClip(
    content = content,
    sensitivity = Sensitivity.NORMAL,
    source = ClipSource.MANUAL,
    ownWrite = false,
    excludedFromRemote = false,
)

class NibbleNodeTest {
    @get:Rule
    val tmp = TemporaryFolder()

    private fun config(dir: File) = NibbleConfig(
        dataDir = dir.path,
        name = dir.name,
        kind = DeviceKind.PHONE,
        bindAddress = "127.0.0.1",
        loopbackDev = true,
        logLevel = LogLevel.INFO,
    )

    private suspend fun create(
        dir: File,
        secrets: SecretStore = MemorySecrets(),
        hooks: PlatformHooks = NoHooks,
        files: FileStorage? = null,
        folders: FolderSharing? = null,
    ) = NibbleNode.create(config(dir), secrets, hooks, files, folders)

    @Test
    fun twoNodesPairSyncAndUnpair() = runBlocking {
        val a = Peer(this, create(tmp.newFolder("a")))
        val b = Peer(this, create(tmp.newFolder("b")))
        a.start()
        b.start()

        a.node.openPairingWindow()
        val window = a.pairing<PairingUpdate.WindowOpened>()
        assertFalse(window.toString(), window.toString().contains(window.uri))
        val event = NodeEvent.Pairing(window).toString()
        assertFalse(event, event.contains(window.uri))
        assertTrue(event, event.contains("<redacted>"))

        val handle = b.node.pairFromUri(window.uri)
        val paired = b.pairing<PairingUpdate.InitiatorSucceeded>()
        assertEquals(handle, paired.handle)
        assertEquals(a.id, paired.info.deviceId)
        assertTrue(paired.info.peerConfirmed)
        assertEquals(b.id, a.pairing<PairingUpdate.Paired>().info.deviceId)
        a.peers { list -> list.any { it.id == b.id && it.state == PeerState.CONNECTED } }
        b.peers { list -> list.any { it.id == a.id && it.state == PeerState.CONNECTED } }

        for ((from, to, text) in listOf(Triple(a, b, "from a: hunter2"), Triple(b, a, "from b: hunter2"))) {
            assertEquals(SubmitResult.Queued, from.node.submitLocalClip(clip(text)))
            val got = to.next<NodeEvent.RemoteClipReceived>()
            assertEquals(text, (got.clip.content as Content.Text).text)
            assertEquals(from.id, got.clip.from)
            assertFalse(got.toString(), got.toString().contains("hunter2"))
        }
        assertFalse(clip("hunter2").toString().contains("hunter2"))
        assertEquals(1, a.node.snapshot().sessions.size)

        // Far too large to go inline: it is pulled. Bytes of one value, which a text would show.
        val data = ByteArray(3 shl 20) { 'h'.code.toByte() }
        byteArrayOf(0x89.toByte(), 'P'.code.toByte(), 'N'.code.toByte(), 'G'.code.toByte(), 13, 10, 26, 10)
            .copyInto(data)
        val image = clip(Content.Image(ImageFormat.PNG, data))
        assertEquals(SubmitResult.Queued, a.node.submitLocalClip(image))
        val got = b.next<NodeEvent.RemoteClipReceived>()
        val content = got.clip.content as Content.Image
        assertEquals(ImageFormat.PNG, content.format)
        assertTrue("other bytes", data.contentEquals(content.data))
        for (shown in listOf(image, image.content, got, got.clip, content).map { it.toString() }) {
            assertTrue(shown, "<${data.size} bytes>" in shown)
            assertTrue("content shown", shown.length < 300 && "104" !in shown.substringAfter("bytes>"))
        }
        withTimeout(WAIT) {
            while (true) {
                val d = a.diagnostics.receive()
                if (d is NodeDiagnostic.Reported && d.event is DiagnosticEvent.SessionUp) break
            }
        }

        a.node.unpair(b.id)
        assertEquals(RemovalReason.LOCAL, a.next<NodeEvent.PeerRemoved>().reason)
        assertEquals(RemovalReason.BY_PEER, b.next<NodeEvent.PeerRemoved>().reason)
        a.peers { it.isEmpty() }
        b.peers { it.isEmpty() }

        a.node.stop()
        a.status<CoreStatus.Stopped>()
        a.close()
        b.close()
        assertEquals(CoreStatus.Stopped, b.node.status.value)
    }

    @Test
    fun sharedFoldersAreBrowsedAndARequestCanBeGivenUp() = runBlocking {
        val tree = OneFolder()
        val a = Peer(this, create(tmp.newFolder("a"), files = MemoryStorage(), folders = tree))
        val b = Peer(this, create(tmp.newFolder("b"), files = MemoryStorage()))
        a.start()
        b.start()
        a.node.openPairingWindow()
        b.node.pairFromUri(a.pairing<PairingUpdate.WindowOpened>().uri)
        a.peers { list -> list.any { it.id == b.id && it.state == PeerState.CONNECTED } }

        for (fail in FAILURES) {
            tree.fail = fail
            assertThrows(ShareException.Missing::class.java) { a.node.shareFolder("x") }
        }
        tree.fail = null
        val shared = a.node.shareFolder("content://tree/top")
        assertFalse(shared.toString(), "top" in shared.toString())
        assertThrows(ShareException.Already::class.java) { a.node.shareFolder("content://tree/top") }
        a.node.changePeerGrants(b.id, PeerGrantsChange(browse = true))
        b.peers { list -> list.any { it.id == a.id && it.mayBrowse == true } }

        val top = b.node.browse(a.id, 0u, emptyList()) as BrowseResult.Listed
        assertEquals(listOf(shared.id), top.entries.map { it.id })
        val listed = b.node.browse(a.id, shared.id, emptyList()) as BrowseResult.Listed
        assertEquals(listOf("private.txt"), listed.entries.map { it.name })
        for (text in listOf(listed.toString(), listed.entries.single().toString())) {
            assertFalse(text, "private" in text)
        }

        for (fail in FAILURES) {
            tree.fail = fail
            assertEquals(
                BrowseResult.Failed(BrowseFailure.NOT_AVAILABLE),
                b.node.browse(a.id, shared.id, emptyList()),
            )
        }
        tree.fail = null

        // Given up: nothing waits any more, and a later request is answered.
        val hold = CountDownLatch(1)
        tree.hold = hold
        val waiting = launch { b.node.browse(a.id, shared.id, emptyList()) }
        delay(500)
        withTimeout(WAIT) { waiting.cancelAndJoin() }
        hold.countDown()
        tree.hold = null
        assertTrue(b.node.browse(a.id, shared.id, emptyList()) is BrowseResult.Listed)
        until { tree.released.get() >= 2 }

        // Closing answers what waits.
        val stuck = CountDownLatch(1)
        tree.hold = stuck
        val last = async { b.node.browse(a.id, shared.id, emptyList()) }
        delay(500)
        b.close()
        assertEquals(BrowseResult.Failed(BrowseFailure.UNREACHABLE), withTimeout(WAIT) { last.await() })
        stuck.countDown()
        assertTrue(a.node.unshareFolder(shared.id))
        assertFalse(a.node.unshareFolder(shared.id))
        a.close()
    }

    /** Keeps what the core asks to announce and whether it asks to browse. */
    private class PairingHooks : PlatformHooks by NoHooks {
        @Volatile
        var advertisement: PairingAdvertisement? = null

        @Volatile
        var browsing = false

        override fun setPairingAdvertisement(advertisement: PairingAdvertisement?) {
            this.advertisement = advertisement
        }

        override fun setPairingBrowsing(on: Boolean) {
            browsing = on
        }
    }

    private suspend fun until(what: () -> Boolean) = withTimeout(WAIT) {
        while (!what()) delay(20)
    }

    private fun wrongFor(code: String) = code.replaceFirstChar { (((it - '0') + 1) % 10).toString() }

    @Test
    fun twoNodesPairWithACodeByAddress() = runBlocking {
        val shows = PairingHooks()
        val looks = PairingHooks()
        val a = Peer(this, create(tmp.newFolder("a"), hooks = shows))
        val b = Peer(this, create(tmp.newFolder("b"), hooks = looks))
        a.start()
        b.start()

        a.node.openPairingCode()
        val shown = a.pairing<PairingUpdate.Code>()
        assertTrue(shown.code, Regex("\\d{4} \\d{4}").matches(shown.code))
        assertFalse(shown.renewed)
        for (text in listOf(shown.toString(), NodeEvent.Pairing(shown).toString())) {
            assertFalse(text, shown.code in text || shown.code.take(4) in text.substringBefore("addresses"))
            assertTrue(text, "<redacted>" in text)
        }
        until { shows.advertisement != null }
        val advertisement = checkNotNull(shows.advertisement)
        assertEquals("2", advertisement.txt["v"]?.decodeToString())
        assertEquals("a", advertisement.txt["n"]?.decodeToString())
        assertEquals("phone", advertisement.txt["k"]?.decodeToString())

        // What the platform would find.
        b.node.setPairingBrowsing(true)
        until { looks.browsing }
        b.node.onDiscovery(
            DiscoveryEvent.PairingResolved(
                advertisement.instance,
                advertisement.txt,
                // Loopback is dropped from what a network announces.
                listOf("192.168.1.2:4000"),
            ),
        )
        val found = withTimeout(WAIT) { b.node.pairingDevices.first { it.isNotEmpty() } }.single()
        assertEquals("a" to DeviceKind.PHONE, found.name to found.kind)
        b.node.onDiscovery(DiscoveryEvent.PairingLost(advertisement.instance))
        withTimeout(WAIT) { b.node.pairingDevices.first { it.isEmpty() } }
        b.node.setPairingBrowsing(false)
        until { !looks.browsing }

        val handle = b.node.pairFromCode(shown.code, shown.addresses)
        assertEquals(handle, b.pairing<PairingUpdate.InitiatorSucceeded>().handle)
        assertEquals(b.id, a.pairing<PairingUpdate.Paired>().info.deviceId)
        until { shows.advertisement == null }
        a.peers { list -> list.any { it.id == b.id && it.state == PeerState.CONNECTED } }
        a.close()
        b.close()
    }

    @Test
    fun wrongCodesGiveNewOnesAndTheThirdLocks() = runBlocking {
        val a = Peer(this, create(tmp.newFolder("a")))
        val b = Peer(this, create(tmp.newFolder("b")))
        a.start()
        b.start()
        assertThrows(FfiException.InvalidCode::class.java) {
            b.node.pairFromCode("1234", listOf("127.0.0.1:1"))
        }
        assertThrows(FfiException.InvalidAddress::class.java) {
            b.node.pairFromCode("12345678", listOf("nowhere"))
        }

        a.node.openPairingCode()
        var shown = a.pairing<PairingUpdate.Code>()
        repeat(3) { attempt ->
            b.node.pairFromCode(wrongFor(shown.code), shown.addresses)
            assertEquals(PairFailure.WrongCode, b.pairing<PairingUpdate.InitiatorFailed>().reason)
            if (attempt < 2) {
                val next = a.pairing<PairingUpdate.Code>()
                assertTrue(next.renewed)
                shown = next
            }
        }
        val closed = a.next<NodeEvent.Pairing> { it.update is PairingUpdate.WindowClosed }.update
        assertEquals(PairingUpdate.WindowClosed(WindowEnd.FAILURES), closed)
        a.node.openPairingCode()
        val locked = a.pairing<PairingUpdate.WindowFailed>()
        assertTrue("$locked", locked.retryInSecs!! in 1uL..30uL)
        // A link works at once.
        a.node.openPairingWindow()
        a.pairing<PairingUpdate.WindowOpened>()
        assertTrue(a.node.peers.value.isEmpty())
        a.close()
        b.close()
    }

    /** Nothing waits for one change to land before the next: none may undo another. */
    @Test
    fun filesCrossAndWhatTheCallbacksThrowEndsThem() = runBlocking {
        val disk = MemoryStorage()
        val a = Peer(this, create(tmp.newFolder("a"), files = MemoryStorage()))
        val b = Peer(this, create(tmp.newFolder("b"), files = disk))
        a.start()
        b.start()
        a.node.openPairingWindow()
        b.node.pairFromUri(a.pairing<PairingUpdate.WindowOpened>().uri)
        b.pairing<PairingUpdate.InitiatorSucceeded>()
        val idb = b.node.identity().deviceId
        a.peers { list -> list.any { it.id == idb && it.state == PeerState.CONNECTED } }
        val ended = Channel<FileTransfer>(Channel.UNLIMITED)
        val watching = launch(start = CoroutineStart.UNDISPATCHED) {
            b.node.fileEvents.collect { if (it is FileEvent.Ended) ended.send(it.transfer) }
        }
        val data = ByteArray(1_000_000) { it.toByte() }

        a.node.sendFiles(idb, listOf(MemorySource("a.bin", data)))
        val first = withTimeout(WAIT) { ended.receive() }.phase as FilePhase.Ended
        assertEquals(listOf("a.bin"), first.saved)
        assertTrue(data.contentEquals(disk.files["a.bin"]))

        // An Error is not an Exception: without the guard, Rust would take it for success.
        for (fail in FAILURES) {
            disk.fail = fail
            a.node.sendFiles(idb, listOf(MemorySource("b.bin", data)))
            val phase = withTimeout(WAIT) { ended.receive() }.phase as FilePhase.Ended
            assertEquals(FileFailure.STORAGE, phase.failed.single().reason)
            assertFalse(disk.files.containsKey("b.bin"))
        }
        assertTrue(b.node.fileChanges.value > 0)
        watching.cancel()
        a.close()
        b.close()
    }

    @Test
    fun clipsWaitUntilTheyAreTakenOrDiscarded() = runBlocking {
        val a = Peer(this, create(tmp.newFolder("a")))
        val b = Peer(this, create(tmp.newFolder("b")))
        a.start()
        b.start()
        a.node.openPairingWindow()
        b.node.pairFromUri(a.pairing<PairingUpdate.WindowOpened>().uri)
        a.peers { list -> list.any { it.id == b.id && it.state == PeerState.CONNECTED } }
        b.peers { list -> list.any { it.id == a.id && it.state == PeerState.CONNECTED } }
        b.node.changePeerGrants(a.id, PeerGrantsChange(receive = ReceiveMode.ASK))
        b.peers { it.single().grants.receive == ReceiveMode.ASK }
        suspend fun waiting(count: Int) =
            withTimeout(WAIT) { b.node.waitingClips.first { it.size == count } }

        a.node.submitLocalClip(clip("private"))
        val text = waiting(1).single()
        assertEquals("private", text.text)
        assertEquals(a.id, text.from)
        assertFalse(text.toString(), text.toString().contains("private"))
        b.node.takeClip(text.id)
        val clip = b.next<NodeEvent.RemoteClipReceived>().clip
        assertEquals(Content.Text("private"), clip.content)
        waiting(0)
        assertThrows(FfiException.UnknownClip::class.java) { b.node.takeClip(text.id) }

        val png = byteArrayOf(0x89.toByte(), 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a, 1)
        a.node.submitLocalClip(clip(Content.Image(ImageFormat.PNG, png)))
        val image = waiting(1).single()
        assertEquals(ImageFormat.PNG, image.image)
        assertTrue(png.contentEquals(b.node.waitingImage(image.id)))
        b.node.discardClip(image.id)
        waiting(0)
        assertEquals(null, b.node.waitingImage(image.id))
        a.close()
        b.close()
    }

    @Test
    fun quickPartialGrantChangesAllLand() = runBlocking {
        val a = Peer(this, create(tmp.newFolder("a")))
        val b = Peer(this, create(tmp.newFolder("b")))
        a.start()
        b.start()
        a.node.openPairingWindow()
        b.node.pairFromUri(a.pairing<PairingUpdate.WindowOpened>().uri)
        a.pairing<PairingUpdate.Paired>()
        val changes = listOf(
            PeerGrantsChange(send = SendMode.NEVER),
            PeerGrantsChange(receive = ReceiveMode.NEVER),
            PeerGrantsChange(sendSensitive = true),
            PeerGrantsChange(receiveSensitive = true),
        )
        repeat(10) {
            changes.forEach { a.node.changePeerGrants(b.id, it) }
            a.node.changePeerGrants(b.id, PeerGrantsChange(send = SendMode.MANUAL))
            a.node.changePeerGrants(b.id, PeerGrantsChange(receive = ReceiveMode.ASK))
        }
        a.node.changePeerGrants(b.id, PeerGrantsChange(send = SendMode.NEVER))
        a.node.changePeerGrants(b.id, PeerGrantsChange(receive = ReceiveMode.NEVER))
        val expected = PeerGrants(
            send = SendMode.NEVER,
            receive = ReceiveMode.NEVER,
            sendSensitive = true,
            receiveSensitive = true,
        )
        a.peers { it.singleOrNull()?.grants == expected }
        a.close()
        b.close()
    }

    @Test
    fun peersAreSeededAfterReopening() = runBlocking {
        val dir = tmp.newFolder("a")
        val secrets = MemorySecrets()
        val a = Peer(this, create(dir, secrets))
        val b = Peer(this, create(tmp.newFolder("b")))
        a.start()
        b.start()
        a.node.openPairingWindow()
        b.node.pairFromUri(a.pairing<PairingUpdate.WindowOpened>().uri)
        a.pairing<PairingUpdate.Paired>()
        a.close()
        b.close()
        val again = create(dir, secrets)
        assertEquals(a.id, again.identity().deviceId)
        assertEquals(listOf(b.id), again.peers.value.map { it.id })
        again.close()
    }

    /** On a node that was never started, commands are only queued: [NibbleNode.close] waits. */
    @Test
    fun closeKeepsWhatWasJustQueued() = runBlocking {
        val dir = tmp.newFolder("a")
        val secrets = MemorySecrets()
        val a = Peer(this, create(dir, secrets))
        val b = Peer(this, create(tmp.newFolder("b")))
        a.start()
        b.start()
        a.node.openPairingWindow()
        b.node.pairFromUri(a.pairing<PairingUpdate.WindowOpened>().uri)
        a.pairing<PairingUpdate.Paired>()
        a.close()
        b.close()

        // The configured name would win over the stored one.
        suspend fun reopen() =
            NibbleNode.create(config(dir).copy(name = null), secrets, NoHooks)
        repeat(20) { i ->
            var node = reopen()
            val grants = node.peers.value.single().grants.copy(send = SendMode.entries[i % 3])
            node.setPeerGrants(b.id, grants)
            node.close()
            node = reopen()
            assertEquals("$i", grants, node.peers.value.single().grants)
            node.setSettings(node.settings().copy(name = "name $i"))
            node.close()
            node = reopen()
            assertEquals("$i", "name $i", node.settings().name)
            node.close()
        }
        val node = reopen()
        node.unpair(b.id)
        node.close()
        val again = reopen()
        assertEquals(emptyList<PeerInfo>(), again.peers.value)
        again.close()
    }

    @Test
    fun badDeviceIdAndLinkAreTypedErrors() = runBlocking {
        val a = Peer(this, create(tmp.newFolder("a")))
        assertThrows(FfiException.NotRunning::class.java) { a.node.openPairingWindow() }
        a.start()
        assertThrows(FfiException.InvalidDeviceId::class.java) { a.node.unpair("not-an-id") }
        val error = assertThrows(FfiException.InvalidLink::class.java) {
            a.node.pairFromUri("nibble://pair?secret-part")
        }
        assertFalse(error.toString(), error.toString().contains("secret-part"))
        assertThrows(FfiException.InvalidAddress::class.java) {
            a.node.addManualAddress(null, "nowhere")
        }
        a.close()
    }

    @Test
    fun aThrowingSecretStoreFailsClosed() = runBlocking {
        for ((i, fail) in FAILURES.withIndex()) {
            for ((j, secrets) in listOf(ThrowingSecrets(fail), UnsavableSecrets(fail)).withIndex()) {
                val dir = tmp.newFolder("s$i$j")
                val error = runCatching { create(dir, secrets) }.exceptionOrNull()
                assertTrue("$error", error is FfiException.Secrets)
                assertFalse("$error", "$error".contains("secret-in"))
                // The directory is free again.
                create(dir).close()
            }
        }
    }

    @Test
    fun aThrowingBindHookFailsTheStart() = runBlocking {
        for ((i, fail) in FAILURES.withIndex()) {
            val a = Peer(this, create(tmp.newFolder("h$i"), hooks = ThrowingHooks(true, fail)))
            a.node.start()
            a.status<CoreStatus.StartFailed>()
            assertFalse(a.node.isRunning())
            // A failed start can be tried again, and close does not wait for a stop.
            a.node.start()
            a.close()
        }
    }

    @Test
    fun otherThrowingHooksLeaveTheNodeRunning() = runBlocking {
        for ((i, fail) in FAILURES.withIndex()) {
            val a = Peer(this, create(tmp.newFolder("o$i"), hooks = ThrowingHooks(false, fail)))
            a.start()
            withTimeout(WAIT) {
                while (true) {
                    val d = a.diagnostics.receive()
                    if (d is NodeDiagnostic.LogLine && "local_interfaces" in d.message) break
                }
            }
            assertTrue(a.node.isRunning())
            a.close()
        }
    }

    /** That warning is the one event that can come on a Java thread, the caller's. */
    @Test
    fun aHookFailingOnTheCallersThreadStillWarns() = runBlocking {
        val caller = Thread.currentThread()
        val hooks = object : PlatformHooks by NoHooks {
            override fun localInterfaces(): List<LocalInterface>? {
                check(Thread.currentThread() != caller)
                return null
            }
        }
        val a = Peer(this, create(tmp.newFolder("a"), hooks = hooks))
        a.start()
        assertThrows(FfiException.InvalidAddress::class.java) {
            a.node.addManualAddress(null, "203.0.113.1:1")
        }
        withTimeout(WAIT) {
            while (true) {
                val d = a.diagnostics.receive()
                if (d is NodeDiagnostic.LogLine && "local_interfaces" in d.message) break
            }
        }
        a.close()
    }

    /** The facade's listener cannot throw; this drives the generated class with one that does. */
    @Test
    fun aThrowingListenerDoesNotStopTheCore() = runBlocking {
        for ((i, fail) in FAILURES.withIndex()) {
            val calls = Channel<Unit>(Channel.UNLIMITED)
            fun boom(): Nothing {
                calls.trySend(Unit)
                throw fail()
            }
            val listener = object : CoreListener {
                override fun onStatus(status: CoreStatus) = boom()
                override fun onRemoteClip(clip: RemoteClip) = boom()
                override fun onClearClip(clear: ClearClip) = boom()
                override fun onWaitingClips(clips: List<WaitingClip>) = boom()
                override fun onPeerState(peer: PeerInfo) = boom()
                override fun onPeerRemoved(deviceId: String, reason: RemovalReason) = boom()
                override fun onPairing(update: PairingUpdate) = boom()
                override fun onLog(level: LogLevel, message: String) = boom()
                override fun onDiagnostic(event: DiagnosticEvent) = boom()
                override fun onFiles(event: FileEvent) = boom()
                override fun onBrowsed(id: ULong, result: BrowseResult) = boom()
            }
            NibbleCore(config(tmp.newFolder("l$i")), MemorySecrets(), NoHooks, listener, null, null).use { core ->
                core.start()
                // The log line at creation, the start's log line and its status.
                withTimeout(WAIT) { repeat(3) { calls.receive() } }
                core.stop()
                // Events still arrive after the earlier ones threw.
                withTimeout(WAIT) { repeat(2) { calls.receive() } }
                assertFalse(core.isRunning())
            }
        }
    }

    @Test
    fun closeIsIdempotentAndLaterCallsFail() = runBlocking {
        val dir = tmp.newFolder("a")
        val secrets = MemorySecrets()
        val node = create(dir, secrets)
        assertThrows(FfiException.DataDirInUse::class.java) { runBlocking { create(dir, secrets) } }
        node.start()
        // Both while the start is still unanswered.
        val other = launch { node.close() }
        node.close()
        other.join()
        node.close()
        assertEquals(CoreStatus.Stopped, node.status.value)
        for (call in listOf<() -> Unit>(
            { node.start() },
            { node.stop() },
            { node.identity() },
            { node.snapshot() },
            { node.submitLocalClip(clip("x")) },
            { node.cancelPairing() },
        )) {
            val error = assertThrows(IllegalStateException::class.java) { call() }
            assertEquals("NibbleNode is closed", error.message)
        }
        create(dir, secrets).close()
    }

    @Test
    fun quickStartStopSequencesEndStopped() = runBlocking {
        val node = create(tmp.newFolder("a"))
        repeat(5) {
            node.start()
            node.start()
            node.stop()
            node.stop()
        }
        node.start()
        node.close()
        assertEquals(CoreStatus.Stopped, node.status.value)
    }

    private suspend fun silent(dir: File, hooks: PlatformHooks = NoHooks) =
        NibbleNode.create(config(dir).copy(listenPolicy = ListenPolicy.SILENT), MemorySecrets(), hooks)

    /** Well within the node's own time limit, so that giving up does not count. */
    private suspend fun NibbleNode.stopSoon() {
        withTimeout(2.seconds) { stopAndWait() }
        assertEquals(CoreStatus.Stopped, status.value)
        assertFalse(isRunning())
    }

    @Test
    fun aSilentStartOpensAndGoesSilentAgain() = runBlocking {
        val node = silent(tmp.newFolder("a"))
        suspend fun until(wanted: (CoreStatus) -> Boolean) {
            withTimeout(WAIT) { node.status.first(wanted) }
        }
        repeat(3) {
            assertEquals(CoreStatus.Silent, withTimeout(WAIT) { node.startAndWait() })
            assertEquals(null, node.snapshot().localAddress)
            repeat(2) {
                node.setListenPolicy(ListenPolicy.OPEN)
                until { it is CoreStatus.Started }
                // Asked again while it runs: what it is now.
                assertTrue(withTimeout(WAIT) { node.startAndWait() } is CoreStatus.Started)
                node.setListenPolicy(ListenPolicy.SILENT)
                until { it == CoreStatus.Silent }
            }
            node.stopSoon()
        }
        node.close()
    }

    @Test
    fun stopAndCloseReturnFromEveryState() = runBlocking {
        val hooks = FlakyBind()
        val dir = tmp.newFolder("a")
        val secrets = MemorySecrets()
        suspend fun node(policy: ListenPolicy) =
            NibbleNode.create(config(dir).copy(listenPolicy = policy), secrets, hooks)
        suspend fun NibbleNode.closeSoon() = withTimeout(2.seconds) { close() }

        // Never started, silent, open.
        node(ListenPolicy.OPEN).closeSoon()
        node(ListenPolicy.SILENT).run { startAndWait(); closeSoon() }
        node(ListenPolicy.OPEN).run { startAndWait(); closeSoon() }
        // Stopped before the start is answered.
        node(ListenPolicy.SILENT).run { start(); stopSoon(); closeSoon() }

        // A start that fails at once: no `Stopped` follows it.
        val node = node(ListenPolicy.OPEN)
        hooks.fail = true
        assertTrue(withTimeout(WAIT) { node.startAndWait() } is CoreStatus.StartFailed)
        withTimeout(2.seconds) { node.stopAndWait() }
        // Opening fails while silent: the run ends by itself, and a start is taken again.
        node.setListenPolicy(ListenPolicy.SILENT)
        assertEquals(CoreStatus.Silent, withTimeout(WAIT) { node.startAndWait() })
        node.setListenPolicy(ListenPolicy.OPEN)
        withTimeout(WAIT) { node.status.first { it == CoreStatus.Stopped } }
        hooks.fail = false
        assertTrue(withTimeout(WAIT) { node.startAndWait() } is CoreStatus.Started)
        node.stopSoon()
        // And the same, stopped instead of started again.
        node.setListenPolicy(ListenPolicy.SILENT)
        node.startAndWait()
        hooks.fail = true
        node.setListenPolicy(ListenPolicy.OPEN)
        withTimeout(2.seconds) { node.stopAndWait() }
        node.closeSoon()
    }

    @Test
    fun aSilentNodePairsAndIsSilentAfterwards() = runBlocking {
        val a = Peer(this, silent(tmp.newFolder("a")))
        val b = Peer(this, create(tmp.newFolder("b")))
        a.node.start()
        a.status<CoreStatus.Silent>()
        b.start()

        a.node.openPairingWindow()
        val window = a.pairing<PairingUpdate.WindowOpened>()
        a.status<CoreStatus.Started>()
        b.node.pairFromUri(window.uri)
        assertEquals(a.id, b.pairing<PairingUpdate.InitiatorSucceeded>().info.deviceId)
        a.pairing<PairingUpdate.Paired>()
        a.status<CoreStatus.Silent>()
        a.peers { list -> list.any { it.id == b.id && it.state == PeerState.OFFLINE } }

        // What was copied while silent goes out at the next connection.
        assertEquals(SubmitResult.Queued, a.node.submitLocalClip(clip("kept")))
        a.node.setListenPolicy(ListenPolicy.OPEN)
        b.next<NodeEvent.RemoteClipReceived> { it.clip.content == Content.Text("kept") }
        a.close()
        b.close()
    }

    @Test
    fun manyCyclesOnOneDirectoryLeakNoThreads() = runBlocking {
        val dir = tmp.newFolder("a")
        val secrets = MemorySecrets()
        suspend fun cycle() {
            val node = create(dir, secrets)
            node.start()
            val started = withTimeout(WAIT) {
                node.status.first { it !is CoreStatus.Stopped }
            }
            // The port of the node before is free again.
            assertTrue("$started", (started as CoreStatus.Started).perInstallPort)
            node.close()
        }
        repeat(5) { cycle() }
        val before = threads()
        repeat(50) { cycle() }
        // Threads of closed cores end shortly after; there is no event for that.
        var after = threads()
        withTimeout(WAIT) {
            while (after > before + 10) {
                delay(20)
                after = threads()
            }
        }
    }

    /** All threads of this process, native ones included. */
    private fun threads(): Int = checkNotNull(File("/proc/self/task").list()).size
}

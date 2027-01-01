// SPDX-License-Identifier: GPL-3.0-or-later
package io.github.mrgryzon.nibble

import android.Manifest
import android.os.Build
import androidx.test.platform.app.InstrumentationRegistry
import io.github.mrgryzon.nibble.core.NibbleNode
import io.github.mrgryzon.nibble.core.NodeEvent
import io.github.mrgryzon.nibble.core.ffi.AdvertisedInstance
import io.github.mrgryzon.nibble.core.ffi.ClipSource
import io.github.mrgryzon.nibble.core.ffi.Content
import io.github.mrgryzon.nibble.core.ffi.CopyFile
import io.github.mrgryzon.nibble.core.ffi.CoreStatus
import io.github.mrgryzon.nibble.core.ffi.DeviceKind
import io.github.mrgryzon.nibble.core.ffi.FileEvent
import io.github.mrgryzon.nibble.core.ffi.FileSource
import io.github.mrgryzon.nibble.core.ffi.LocalClip
import io.github.mrgryzon.nibble.core.ffi.LogLevel
import io.github.mrgryzon.nibble.core.ffi.NibbleConfig
import io.github.mrgryzon.nibble.core.ffi.PairingAdvertisement
import io.github.mrgryzon.nibble.core.ffi.PairingUpdate
import io.github.mrgryzon.nibble.core.ffi.PeerGrants
import io.github.mrgryzon.nibble.core.ffi.PeerGrantsChange
import io.github.mrgryzon.nibble.core.ffi.PlatformHooks
import io.github.mrgryzon.nibble.core.ffi.SecretStore
import io.github.mrgryzon.nibble.core.ffi.Sensitivity
import io.github.mrgryzon.nibble.core.ffi.SubmitResult
import java.io.File
import java.util.concurrent.ConcurrentHashMap
import kotlin.time.Duration.Companion.seconds
import kotlinx.coroutines.CoroutineStart
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.Job
import kotlinx.coroutines.MainScope
import kotlinx.coroutines.channels.Channel
import kotlinx.coroutines.flow.first
import kotlinx.coroutines.launch
import kotlinx.coroutines.withContext
import kotlinx.coroutines.withTimeout
import org.junit.Assert.assertEquals
import org.junit.Assume.assumeTrue

internal val WAIT = 30.seconds

/**
 * Skips the test without the local network permission. It is granted first, unless the run has
 * `-e grant false`, which is how the suite is run without it.
 */
internal fun requireLocalNetwork() {
    if (Build.VERSION.SDK_INT >= 37 &&
        InstrumentationRegistry.getArguments().getString("grant") != "false"
    ) {
        instrumentation.uiAutomation.grantRuntimePermission(
            context.packageName,
            Manifest.permission.ACCESS_LOCAL_NETWORK,
        )
    }
    assumeTrue("needs ACCESS_LOCAL_NETWORK", !localNetworkBlocked(context))
}

private class MemorySecrets : SecretStore {
    private val values = ConcurrentHashMap<String, ByteArray>()

    override fun load(key: String): ByteArray? = values[key]

    override fun store(key: String, value: ByteArray) {
        values[key] = value
    }

    override fun delete(key: String) {
        values.remove(key)
    }
}

/**
 * The other device: a second node in this process, on the same Wi-Fi addresses, or only on
 * [bind]. It advertises and browses nothing; [advertisement] is what it would advertise.
 */
internal class OtherDevice private constructor(private val bind: String?, private val name: String) {
    private val secrets = MemorySecrets()
    private val wifi = WifiInterfaces(context)
    private val dir = File(context.cacheDir, "other-device")
    private lateinit var node: NibbleNode
    private lateinit var job: Job
    private lateinit var fileJob: Job

    /** Where it stores what it receives. */
    val disk = DirStorage(File(context.cacheDir, "other-files"))

    /** How it opens the folders it shares. */
    val shares = DirShares()

    /** Its transfers that are over, and its questions. */
    val fileEvents = Channel<FileEvent>(Channel.UNLIMITED)
    private lateinit var updates: Channel<PairingUpdate>

    @Volatile
    var advertisement: AdvertisedInstance? = null
        private set

    /** What it would announce while it shows a code. */
    @Volatile
    var codeAdvertisement: PairingAdvertisement? = null
        private set

    /** The texts that arrived there, in order. */
    val received = Channel<String>(Channel.UNLIMITED)

    /** The images that arrived there, in order. */
    val images = Channel<Content.Image>(Channel.UNLIMITED)

    /** Stays the same when it is opened again, and can be asked while it is stopped. */
    lateinit var id: String
        private set
    val peers get() = node.peers

    var port = 0
        private set

    fun pair(link: String) = node.pairFromUri(link)

    fun cancel() = node.cancelPairing()

    fun enter(code: String, address: String) = node.pairFromCode(code, listOf(address))

    suspend fun openCode(): PairingUpdate.Code {
        node.openPairingCode()
        val shown = next<PairingUpdate.Code>()
        await("the announcement of the code") { codeAdvertisement != null }
        return shown
    }

    /** As if [text] had been copied there. */
    fun send(text: String, sensitivity: Sensitivity = Sensitivity.NORMAL) =
        send(Content.Text(text), sensitivity)

    fun send(content: Content, sensitivity: Sensitivity = Sensitivity.NORMAL) {
        val clip = LocalClip(
            content,
            sensitivity,
            ClipSource.MANUAL,
            ownWrite = false,
            excludedFromRemote = false,
        )
        assertEquals(SubmitResult.Queued, node.submitLocalClip(clip))
    }

    fun sendFiles(deviceId: String, vararg files: FileSource) =
        node.sendFiles(deviceId, files.toList())

    fun cancelFiles(id: ULong) = node.cancelFiles(id)

    fun unpair(deviceId: String) = node.unpair(deviceId)

    fun setPeerGrants(deviceId: String, grants: PeerGrants) = node.setPeerGrants(deviceId, grants)

    fun share(folder: File) = node.shareFolder(folder.path)

    fun unshare(id: UInt) = node.unshareFolder(id)

    fun unshareAll() = node.sharedFolders().forEach { node.unshareFolder(it.id) }

    fun mayBrowse(deviceId: String, on: Boolean) =
        node.changePeerGrants(deviceId, PeerGrantsChange(browse = on))

    suspend fun browse(deviceId: String, folder: UInt, vararg path: String) =
        node.browse(deviceId, folder, path.toList())

    fun copyFiles(deviceId: String, folder: UInt, path: List<String>, vararg files: CopyFile) =
        node.copyFiles(deviceId, folder, path, files.toList())

    suspend inline fun <reified T : PairingUpdate> next(): T = withTimeout(WAIT) {
        var found: T? = null
        while (found == null) found = receive() as? T
        found
    }

    suspend fun receive(): PairingUpdate = updates.receive()

    suspend fun openWindow(): String {
        node.openPairingWindow()
        return next<PairingUpdate.WindowOpened>().uri
    }

    /** A new node with the same identity and peers. */
    suspend fun open() {
        advertisement = null
        val config = NibbleConfig(
            dataDir = dir.path,
            name = name,
            kind = DeviceKind.DESKTOP,
            bindAddress = bind,
            logLevel = LogLevel.INFO,
        )
        val hooks = object : PlatformHooks by wifi {
            override fun setDiscoveryAdvertisement(instance: AdvertisedInstance?) {
                if (instance != null) advertisement = instance
            }

            override fun setPairingAdvertisement(advertisement: PairingAdvertisement?) {
                codeAdvertisement = advertisement
            }
        }
        node = NibbleNode.create(config, secrets, hooks, disk, shares)
        id = node.identity().deviceId
        val pairings = Channel<PairingUpdate>(Channel.UNLIMITED)
        updates = pairings
        job = MainScope().launch(start = CoroutineStart.UNDISPATCHED) {
            node.events.collect {
                if (it is NodeEvent.Pairing) pairings.send(it.update)
                if (it is NodeEvent.RemoteClipReceived) {
                    when (val content = it.clip.content) {
                        is Content.Text -> received.send(content.text)
                        is Content.Image -> images.send(content)
                    }
                }
            }
        }
        fileJob = MainScope().launch(start = CoroutineStart.UNDISPATCHED) {
            node.fileEvents.collect { fileEvents.send(it) }
        }
        node.start()
        val status = withTimeout(WAIT) { node.status.first { it !is CoreStatus.Stopped } }
        port = (status as CoreStatus.Started).localAddress.substringAfterLast(':').toInt()
        await("the other advertisement") { advertisement != null }
    }

    /** Stops the node; [open] starts it again. */
    suspend fun stop() {
        node.close()
        job.cancel()
        fileJob.cancel()
    }

    /** Forgets where its peers are, so that only they can dial. */
    fun forgetAddresses() {
        check(File(dir, "addrs.json").delete())
    }

    suspend fun close() {
        stop()
        withContext(Dispatchers.Main) { wifi.unregister() }
    }

    companion object {
        suspend fun start(bind: String? = null, name: String = "Test PC"): OtherDevice {
            val other = OtherDevice(bind, name)
            withContext(Dispatchers.Main) { other.wifi.register() }
            await("Wi-Fi addresses") { other.wifi.localInterfaces().any { '.' in it.ip } }
            other.dir.deleteRecursively()
            other.disk.dir.deleteRecursively()
            other.open()
            return other
        }
    }
}

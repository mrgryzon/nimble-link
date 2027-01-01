// SPDX-License-Identifier: GPL-3.0-or-later
package io.github.mrgryzon.nibble

import android.annotation.SuppressLint
import android.content.BroadcastReceiver
import android.content.Context
import android.content.Intent
import android.content.IntentFilter
import android.location.LocationManager
import android.os.Build
import android.os.PowerManager
import android.os.SystemClock
import android.provider.Settings
import android.util.Log
import android.net.Uri
import io.github.mrgryzon.nibble.core.KeystoreSecretStore
import io.github.mrgryzon.nibble.core.NibbleNode
import io.github.mrgryzon.nibble.core.NodeDiagnostic
import io.github.mrgryzon.nibble.core.NodeEvent
import io.github.mrgryzon.nibble.core.ffi.AdvertisedInstance
import io.github.mrgryzon.nibble.core.ffi.CopyFile
import io.github.mrgryzon.nibble.core.ffi.BrowseResult
import io.github.mrgryzon.nibble.core.ffi.BrowseFailure
import io.github.mrgryzon.nibble.core.ffi.ClipSource
import io.github.mrgryzon.nibble.core.ffi.Content
import io.github.mrgryzon.nibble.core.ffi.CoreStatus
import io.github.mrgryzon.nibble.core.ffi.DeviceIdentity
import io.github.mrgryzon.nibble.core.ffi.DeviceKind
import io.github.mrgryzon.nibble.core.ffi.DiagnosticEvent
import io.github.mrgryzon.nibble.core.ffi.Diagnostics
import io.github.mrgryzon.nibble.core.ffi.FfiException
import io.github.mrgryzon.nibble.core.ffi.ItemId
import io.github.mrgryzon.nibble.core.ffi.ListenPolicy
import io.github.mrgryzon.nibble.core.ffi.LocalClip
import io.github.mrgryzon.nibble.core.ffi.LogLevel
import io.github.mrgryzon.nibble.core.ffi.NetworkEvent
import io.github.mrgryzon.nibble.core.ffi.NibbleConfig
import io.github.mrgryzon.nibble.core.ffi.PairFailure
import io.github.mrgryzon.nibble.core.ffi.PairingAdvertisement
import io.github.mrgryzon.nibble.core.ffi.PairingDevice
import io.github.mrgryzon.nibble.core.ffi.PairingUpdate
import io.github.mrgryzon.nibble.core.ffi.PeerGrantsChange
import io.github.mrgryzon.nibble.core.ffi.PeerInfo
import io.github.mrgryzon.nibble.core.ffi.PeerState
import io.github.mrgryzon.nibble.core.ffi.RemovalReason
import io.github.mrgryzon.nibble.core.ffi.PlatformHooks
import io.github.mrgryzon.nibble.core.ffi.Sensitivity
import io.github.mrgryzon.nibble.core.ffi.SharedFolder
import io.github.mrgryzon.nibble.core.ffi.ShareException
import io.github.mrgryzon.nibble.core.ffi.SkipReason
import io.github.mrgryzon.nibble.core.ffi.SubmitResult
import io.github.mrgryzon.nibble.core.ffi.WindowEnd
import java.io.File
import io.github.mrgryzon.nibble.core.ffi.FileEvent
import io.github.mrgryzon.nibble.core.ffi.FilePhase
import io.github.mrgryzon.nibble.core.ffi.FileTransfer
import io.github.mrgryzon.nibble.core.ffi.WaitingClip
import kotlinx.coroutines.CoroutineScope
import kotlinx.coroutines.CoroutineStart
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.Job
import kotlinx.coroutines.MainScope
import kotlinx.coroutines.async
import kotlinx.coroutines.cancel
import kotlinx.coroutines.channels.Channel
import kotlinx.coroutines.coroutineScope
import kotlinx.coroutines.delay
import kotlinx.coroutines.flow.MutableStateFlow
import kotlinx.coroutines.flow.asStateFlow
import kotlinx.coroutines.flow.first
import kotlinx.coroutines.flow.mapNotNull
import kotlinx.coroutines.flow.update
import kotlinx.coroutines.launch
import kotlinx.coroutines.sync.Mutex
import kotlinx.coroutines.sync.withLock
import kotlinx.coroutines.withContext
import kotlinx.coroutines.withTimeoutOrNull

private const val TAG = "NibbleSync"
private const val CORE_TAG = "NibbleCore"

/** What the UI and the notification show. */
sealed interface SyncState {
    data object Stopped : SyncState
    data object Starting : SyncState
    /** On, but there is no Wi-Fi address to listen on: the core is stopped. */
    data object NoWifi : SyncState
    /** [blocked]: the local network permission is missing, so no device can be reached. */
    data class Running(val connected: Int, val blocked: Boolean = false) : SyncState
    /** On, and by "Where to sync" nothing listens or announces. [blocked] as in [Running]. */
    data class Silent(val why: Silence, val blocked: Boolean = false) : SyncState
    data class Failed(val reason: Failure) : SyncState
}

enum class Failure { IDENTITY, IN_USE, NETWORK, OTHER }

/** How long a changed network has to stay before the node follows it. */
private const val SETTLE_MS = 500L

/** The first and the longest wait before a failed start is tried again. */
private const val RETRY_MS = 2_000L
private const val RETRY_MAX_MS = 300_000L

/** How long a send waits for the node to run, and how long it may take in all. */
internal const val START_WAIT_MS = 5_000L
internal const val SEND_LIMIT_MS = 6_000L

/** How often the progress notification follows. */
private const val PROGRESS_MS = 1_000L

/** As many as one offer can hold (docs/protocol/11 §11.2). */
internal const val MAX_FILES = 128

/** What became of files the user wanted to send. */
internal sealed interface FilesSent {
    data class Started(val device: String) : FilesSent

    /** The device is not connected: they go when it is. */
    data class Waiting(val device: String) : FilesSent

    data object SyncOff : FilesSent

    data object NotRunning : FilesSent

    data object NoDevice : FilesSent

    data object TooMany : FilesSent

    data object Unreadable : FilesSent
}

/** Seconds (docs/protocol/03 §3.2). */
internal fun keepAliveSeconds(screenOn: Boolean): UInt = if (screenOn) 25u else 240u

/**
 * Owns the one node of the process: it outlives the service instances, because a new node must
 * not open the data directory before the old one has closed it.
 *
 * Invariant: everything here runs on the main thread, and only the one coroutine in `init`
 * creates, starts, stops and closes nodes. It finishes a step and then works towards the newest
 * request and network, so those in between are skipped and the last one wins.
 */
@SuppressLint("StaticFieldLeak") // Only ever the application context.
internal object NodeRunner {
    data class Request(val context: Context?, val on: Boolean, val number: Int)

    private val requests = MutableStateFlow(Request(null, on = false, number = 0))
    /** Something to follow has changed. */
    private val wake = Channel<Unit>(Channel.CONFLATED)
    private val mutableState = MutableStateFlow<SyncState>(SyncState.Stopped)
    val state = mutableState.asStateFlow()

    /** With "Chosen networks": the current Wi-Fi's name, if it can be read. Never log it. */
    private val mutableNetworkName = MutableStateFlow<String?>(null)
    val networkName = mutableNetworkName.asStateFlow()

    private val mutablePairing = MutableStateFlow<PairingState>(PairingState.Idle)
    val pairing = mutablePairing.asStateFlow()

    /** The devices that show a code, while [browsePairing] is on. **Untrusted.** */
    private val mutableFound = MutableStateFlow<List<PairingDevice>>(emptyList())
    val found = mutableFound.asStateFlow()

    /** Whether the last window we asked for has an 8-digit code. */
    private var showsDigits = false

    /** What waits until the user takes it. **The text is private**: never logged or saved. */
    private val mutableWaiting = MutableStateFlow<List<WaitingClip>>(emptyList())
    val waiting = mutableWaiting.asStateFlow()

    /** The paired devices. Without a node: as they were last known, all offline. */
    private val mutablePeers = MutableStateFlow<List<PeerInfo>>(emptyList())
    val peers = mutablePeers.asStateFlow()

    /** Whether there is a node that takes changes of the devices, running or not. */
    private val mutableChangeable = MutableStateFlow(false)
    val changeable = mutableChangeable.asStateFlow()

    /** Why the last connection with a device ended or was not made, by device ID. */
    private val mutableProblems = MutableStateFlow<Map<String, LinkProblem>>(emptyMap())
    val problems = mutableProblems.asStateFlow()

    /** The transfers that are not over. **File names are private**: never logged or saved. */
    private val mutableTransfers = MutableStateFlow<List<FileTransfer>>(emptyList())
    val transfers = mutableTransfers.asStateFlow()

    /** The last transfer that is over, until it is dismissed. */
    private val mutableOutcome = MutableStateFlow<Outcome?>(null)
    val outcome = mutableOutcome.asStateFlow()

    /** Where received files go; null without a node. */
    private val mutableFolder = MutableStateFlow<String?>(null)
    val folder = mutableFolder.asStateFlow()

    /** The folders we share; null without a node. */
    private val mutableShared = MutableStateFlow<List<SharedFolder>?>(null)
    val shared = mutableShared.asStateFlow()

    /** One change of the lasting permissions at a time: taking one and recording what for. */
    private val grants = Mutex()

    /** The copies made for the transfers we send. */
    private val copies = mutableMapOf<ULong, Copies>()

    /** The last word on every device that was paired, to name one that has just left. */
    private val known = mutableMapOf<String, PeerInfo>()

    private var session: Session? = null

    /** One for the process: a clear that is still due outlives the session. */
    private var writer: ClipboardWriter? = null

    /** For tests: the marker of the clip that waits to be cleared. */
    val clearDue: String? get() = writer?.due

    /** For tests: the current node, and whether the newest request has been dealt with. */
    val node: NibbleNode? get() = session?.node
    val nsd: Nsd? get() = session?.nsd
    var handled = 0
        private set
    val idle: Boolean get() = handled == requests.value.number

    init {
        MainScope().launch {
            for (ignored in wake) step()
        }
    }

    fun request(context: Context, on: Boolean) {
        requests.update { Request(context.applicationContext, on, it.number + 1) }
        wake.trySend(Unit)
    }

    private suspend fun step() {
        val request = requests.value
        val context = request.context ?: return
        if (!request.on) {
            session?.close()
            session = null
            mutableState.value = SyncState.Stopped
        } else {
            if (session == null) {
                mutableState.value = SyncState.Starting
                session = open(context)
            }
            session?.follow(asked = request.number != handled)
        }
        handled = request.number
    }

    /** The setting, its list, or what reading a Wi-Fi name needs may have changed. */
    fun whereChanged() {
        wake.trySend(Unit)
    }

    /** A window of ours has the focus, so the clipboard can be looked at. */
    fun windowFocused() {
        writer?.clearDue()
    }

    private val sending = Mutex()

    /**
     * Sends what [read] returns, one send at a time. [read] is only called once there is a
     * running node with a paired device; if it returns null, nothing happens and the result is
     * null. It is told whether any device may get sensitive content. Each step has its own
     * time limit: waiting for the node, reading a picture and waiting for the core's answer.
     */
    suspend fun send(
        context: Context,
        read: suspend (sensitiveAllowed: Boolean) -> ClipContent?,
    ): SendResult? {
        if (!syncWanted(context)) return SendResult.SyncOff
        return sending.withLock { submit(context, read) }
    }

    private suspend fun submit(
        context: Context,
        read: suspend (sensitiveAllowed: Boolean) -> ClipContent?,
    ): SendResult? {
        fun SyncState.up() = this is SyncState.Running || this is SyncState.Silent
        if (!state.value.up()) {
            // The service is up and knows that there is no Wi-Fi: no use waiting.
            if (state.value == SyncState.NoWifi) return SendResult.NotRunning
            // The process may have just been started for this.
            SyncService.start(context)
            withTimeoutOrNull(START_WAIT_MS) { state.first { it.up() } }
        }
        val node = session?.takeIf { it.running }?.node ?: return SendResult.NotRunning
        val peers = node.peers.value
        if (peers.isEmpty()) return SendResult.NoDevice
        val content = read(peers.any { it.grants.sendSensitive })
        return when (content) {
            null -> null
            is ClipContent.Skip -> SendResult.Skipped(content.reason)
            ClipContent.Unreadable -> SendResult.ImageUnreadable
            is ClipContent.Text ->
                submit(node, Content.Text(content.text), content.sensitive, content.auto)
            is ClipContent.Image ->
                when (val image = ImageLoader.load(context, content.uri, content.done)) {
                    Loaded.TooLarge -> SendResult.ImageTooLarge
                    Loaded.Unreadable -> SendResult.ImageUnreadable
                    is Loaded.Image -> submit(
                        node,
                        Content.Image(image.format, image.data),
                        content.sensitive,
                        content.auto,
                    )
                }
        }
    }

    private suspend fun submit(
        node: NibbleNode,
        content: Content,
        sensitive: Boolean,
        auto: Boolean,
    ): SendResult = withTimeoutOrNull(SEND_LIMIT_MS) { offer(node, content, sensitive, auto) }
        ?: SendResult.NotRunning

    private suspend fun offer(
        node: NibbleNode,
        content: Content,
        sensitive: Boolean,
        auto: Boolean,
    ): SendResult =
        coroutineScope {
            // Listens before the submit. After `Queued` exactly one of the two follows.
            val answer = async(start = CoroutineStart.UNDISPATCHED) {
                node.diagnostics
                    .mapNotNull { (it as? NodeDiagnostic.Reported)?.event }
                    .first {
                        it is DiagnosticEvent.LocalItemCreated || it is DiagnosticEvent.LocalSkipped
                    }
            }
            val clip = LocalClip(
                content,
                if (sensitive) Sensitivity.SENSITIVE else Sensitivity.NORMAL,
                if (auto) ClipSource.AUTO else ClipSource.MANUAL,
                ownWrite = false,
                excludedFromRemote = false,
            )
            val submitted = try {
                // A picture is copied and hashed here: not on the main thread.
                withContext(Dispatchers.Default) { node.submitLocalClip(clip) }
            } catch (_: IllegalStateException) {
                SubmitResult.Skipped(SkipReason.NotRunning) // The node is closing.
            }
            when (submitted) {
                is SubmitResult.Skipped -> {
                    answer.cancel()
                    SendResult.Skipped(submitted.reason)
                }
                SubmitResult.Queued -> when (val event = answer.await()) {
                    is DiagnosticEvent.LocalSkipped -> SendResult.Skipped(event.reason)
                    is DiagnosticEvent.LocalItemCreated -> delivery(
                        event.offered.toInt(),
                        sensitive,
                        image = content is Content.Image,
                        silent = state.value is SyncState.Silent,
                    )
                    else -> SendResult.NotRunning // Filtered out above.
                }
            }
        }

    /** A node to hand files to; it need not be running: they wait. */
    private suspend fun awaitNode(): NibbleNode? {
        withTimeoutOrNull(START_WAIT_MS) { mutableChangeable.first { it } }
        return session?.node
    }

    /**
     * Sends the files behind [uris] to one device. The permission to read them must last as
     * long as the transfer, so this is for [SyncService], which holds it.
     */
    suspend fun sendFiles(context: Context, deviceId: String, uris: List<Uri>): FilesSent {
        if (!syncWanted(context)) return FilesSent.SyncOff
        if (uris.isEmpty()) return FilesSent.Unreadable
        if (uris.size > MAX_FILES) return FilesSent.TooMany
        awaitNode() ?: return FilesSent.NotRunning
        val made = Copies.of(context)
        val sources = uris.map { FileSources.prepare(context, it, made) ?: return made.failed() }
        // Preparing takes time: the node is asked for again.
        val node = session?.node ?: return made.gone(FilesSent.NotRunning)
        val peer = node.peers.value.find { it.id == deviceId }
            ?: return made.gone(FilesSent.NoDevice)
        val id = try {
            node.sendFiles(deviceId, sources)
        } catch (_: IllegalStateException) {
            return made.gone(FilesSent.NotRunning)
        } catch (_: FfiException) {
            return made.gone(FilesSent.NoDevice)
        }
        copies[id] = made
        val name = context.resources.shownName(peer.name, peer.kind)
        return if (peer.state == PeerState.CONNECTED) {
            FilesSent.Started(name)
        } else {
            FilesSent.Waiting(name)
        }
    }

    private fun Copies.gone(result: FilesSent): FilesSent {
        delete()
        return result
    }

    private fun Copies.failed() = gone(FilesSent.Unreadable)

    /** It goes on the clipboard as a received clip. False: it is not there any more. */
    fun takeClip(id: ItemId): Boolean = waitingCall { it.takeClip(id) }

    /** False: it is not there any more. */
    fun discardClip(id: ItemId): Boolean = waitingCall { it.discardClip(id) }

    private fun waitingCall(call: (NibbleNode) -> Unit): Boolean = try {
        session?.node?.let(call) != null
    } catch (_: IllegalStateException) {
        false // The node is closing.
    } catch (_: FfiException) {
        false
    }

    suspend fun waitingImage(id: ItemId): ByteArray? = try {
        session?.node?.waitingImage(id)
    } catch (_: IllegalStateException) {
        null
    }

    fun previewsChanged() {
        session?.refreshNotices()
    }

    fun answerFiles(id: ULong, accept: Boolean) = change { it.answerFiles(id, accept) }

    fun cancelFiles(id: ULong) = change { it.cancelFiles(id) }

    fun dismissOutcome() {
        mutableOutcome.value = null
    }

    /**
     * The folder for received files, a tree the user picked or null for the default. False if it
     * cannot be used. Keeps the permission for it.
     */
    suspend fun setFolder(context: Context, tree: Uri?): Boolean = grants.withLock {
        val node = session?.node ?: return false
        val flags = Intent.FLAG_GRANT_READ_URI_PERMISSION or Intent.FLAG_GRANT_WRITE_URI_PERMISSION
        val set = try {
            tree?.let { context.contentResolver.takePersistableUriPermission(it, flags) }
            withContext(Dispatchers.IO) { node.setFileFolder(tree?.toString()) }
            true
        } catch (_: SecurityException) {
            false
        } catch (_: IllegalStateException) {
            false
        } catch (_: FfiException) {
            false
        }
        if (set) mutableFolder.value = tree?.toString() ?: DEFAULT_FOLDER
        releaseUnused(context, node)
        set
    }

    /** Shares a folder the user picked, with a lasting read permission. Null: done. */
    suspend fun shareFolder(context: Context, tree: Uri): ShareProblem? = grants.withLock {
        val node = session?.node ?: return ShareProblem.NOT_RUNNING
        if (tree.authority != STORAGE_PROVIDER) return ShareProblem.UNSUPPORTED
        val problem = try {
            context.contentResolver
                .takePersistableUriPermission(tree, Intent.FLAG_GRANT_READ_URI_PERMISSION)
            withContext(Dispatchers.IO) { node.shareFolder(tree.toString()) }
            null
        } catch (e: ShareException) {
            ShareProblem.of(e)
        } catch (_: SecurityException) {
            ShareProblem.MISSING
        } catch (_: IllegalStateException) {
            ShareProblem.NOT_RUNNING
        }
        refreshShared(node)
        releaseUnused(context, node)
        problem
    }

    suspend fun unshareFolder(context: Context, id: UInt) = grants.withLock {
        val node = session?.node ?: return
        try {
            node.unshareFolder(id)
        } catch (_: IllegalStateException) {
            return // The node is closing.
        }
        refreshShared(node)
        releaseUnused(context, node)
    }

    private fun refreshShared(node: NibbleNode) {
        try {
            mutableShared.value = node.sharedFolders()
        } catch (_: IllegalStateException) {
            // The node is closing.
        }
    }

    /**
     * Gives back the lasting permissions that nothing needs. Reading and writing are apart: a
     * shared folder is read, and the folder for received files, and one a transfer still writes
     * to, are read and written.
     */
    private fun releaseUnused(context: Context, node: NibbleNode) {
        val (written, read) = try {
            val written = node.fileTransfers().mapNotNull { it.folder } + listOfNotNull(node.fileFolder())
            written.toSet() to (written + node.sharedFolders().map { it.location }).toSet()
        } catch (_: IllegalStateException) {
            return // The node is closing; too many permissions until the next change.
        }
        val resolver = context.contentResolver
        resolver.persistedUriPermissions.forEach {
            val uri = it.uri.toString()
            var flags = 0
            if (it.isWritePermission && uri !in written) flags = Intent.FLAG_GRANT_WRITE_URI_PERMISSION
            if (it.isReadPermission && uri !in read) {
                flags = flags or Intent.FLAG_GRANT_READ_URI_PERMISSION
            }
            if (flags != 0) runCatching { resolver.releasePersistableUriPermission(it.uri, flags) }
        }
    }

    /**
     * What is in a folder of another device ([folder] 0: its shared folders). **Untrusted** and
     * private. Cancelling gives the request up.
     */
    suspend fun browse(deviceId: String, folder: UInt, path: List<String>): BrowseResult {
        val unreachable = BrowseResult.Failed(BrowseFailure.UNREACHABLE)
        val node = session?.node ?: return unreachable
        return try {
            node.browse(deviceId, folder, path)
        } catch (_: IllegalStateException) {
            unreachable
        } catch (_: FfiException) {
            unreachable
        }
    }

    /** Copies files of another device; they show up in [transfers]. False if that did not work. */
    fun copyFiles(deviceId: String, folder: UInt, path: List<String>, files: List<CopyFile>): Boolean =
        try {
            session?.node?.copyFiles(deviceId, folder, path, files) != null
        } catch (_: IllegalStateException) {
            false
        } catch (_: FfiException) {
            false
        }

    /** Only for an explicit user action (docs/protocol/02 §2.2). */
    fun openPairingWindow() = onNode {
        showsDigits = false
        it.openPairingWindow()
        mutablePairing.value = PairingState.Opening()
    }

    /** As [openPairingWindow], with an 8-digit code. */
    fun openPairingCode() = onNode {
        showsDigits = true
        it.openPairingCode()
        mutablePairing.value = PairingState.Opening(digits = true)
    }

    /** A new window of the kind that was shown last. */
    fun openAgain() = if (showsDigits) openPairingCode() else openPairingWindow()

    /** Only for the "Pair" button: one attempt with the typed [code] at one device. */
    fun pairWithCode(code: String, addresses: List<String>) = onNode {
        mutablePairing.value =
            PairingState.Connecting(it.pairFromCode(code, addresses), typed = true)
    }

    /** Only while the list of devices is on the screen. */
    fun browsePairing(on: Boolean) {
        if (!on) mutableFound.value = emptyList()
        change { it.setPairingBrowsing(on) }
    }

    /** What we are called; null without a node. */
    fun ownName(): String? = snapshot()?.first?.name

    /** Only for a scan or the "Pair" button (docs/protocol/02 §2.1). */
    fun pair(link: String) = onNode {
        mutablePairing.value = PairingState.Connecting(it.pairFromUri(link))
    }

    /** Our code is no longer on the screen: nobody may use it. */
    fun closePairingWindow() {
        if (!mutablePairing.value.showsCode) return
        cancelPairing()
        mutablePairing.value = PairingState.WindowEnded(WindowEnd.CANCELLED)
    }

    /** Cancels what still runs and forgets the result. */
    fun dismissPairing() {
        if (mutablePairing.value.active) cancelPairing()
        mutablePairing.value = PairingState.Idle
    }

    fun unpair(deviceId: String) = change { it.unpair(deviceId) }

    /** The outcome, whatever it is, shows in [peers]. */
    fun changeGrants(deviceId: String, grants: PeerGrantsChange) =
        change { it.changePeerGrants(deviceId, grants) }

    /** For the diagnostics page; null without a node. */
    fun snapshot(): Pair<DeviceIdentity, Diagnostics>? = try {
        session?.node?.let { it.identity() to it.snapshot() }
    } catch (_: IllegalStateException) {
        null // The node is closing.
    }

    /** Also on a stopped node: the core keeps what it is told. */
    private fun change(call: (NibbleNode) -> Unit) {
        try {
            session?.node?.let(call)
        } catch (_: IllegalStateException) {
            // The node is closing.
        } catch (_: FfiException) {
            // Already removed.
        }
    }

    private fun cancelPairing() {
        try {
            session?.node?.cancelPairing()
        } catch (_: IllegalStateException) {
            // The node is closing, which cancels too.
        }
    }

    /** Runs [call] for a pairing request; a failure becomes the state. No error text is kept. */
    private fun onNode(call: (NibbleNode) -> Unit) {
        val node = session?.takeIf { it.running }?.node
        val error = if (node == null) {
            PairingError.Stopped
        } else {
            try {
                call(node)
                return
            } catch (_: IllegalStateException) {
                PairingError.Stopped
            } catch (e: FfiException) {
                when (e) {
                    is FfiException.InvalidLink -> PairingError.Link(PairFailure.InvalidLink)
                    is FfiException.OwnLink -> PairingError.Link(PairFailure.OwnLink)
                    is FfiException.InvalidAddress -> PairingError.Address
                    is FfiException.PairingBusy -> PairingError.Busy
                    is FfiException.NotRunning -> PairingError.Stopped
                    else -> PairingError.Unavailable
                }
            }
        }
        mutablePairing.value = PairingState.Failed(error)
    }

    /** A session with a stopped node, or null with the state at [SyncState.Failed]. */
    private suspend fun open(context: Context): Session? {
        val wifi = WifiInterfaces(context)
        val nsd = Nsd(context)
        return try {
            wifi.register()
            // No offer survives its node, so no copy is needed.
            copies.clear()
            withContext(Dispatchers.IO) { Copies.clean(context) }
            val node = try {
                createNode(context, ServiceHooks(wifi, nsd))
            } catch (@Suppress("TooGenericExceptionCaught") e: Exception) {
                wifi.unregister()
                throw e
            }
            val clipboard = writer ?: ClipboardWriter(context).also { writer = it }
            mutableFolder.value = withContext(Dispatchers.IO) { node.fileFolder() }
            mutableShared.value = node.sharedFolders()
            Session(context, node, wifi, nsd, clipboard)
        } catch (@Suppress("TooGenericExceptionCaught") e: Exception) {
            // The core's error texts hold paths and causes, never secrets.
            Log.e(TAG, "cannot start: ${e.javaClass.simpleName} ${e.message}")
            val failure = when (e) {
                is FfiException.Secrets, is FfiException.Identity -> Failure.IDENTITY
                is FfiException.DataDirInUse -> Failure.IN_USE
                else -> Failure.OTHER
            }
            mutableState.value = SyncState.Failed(failure)
            null
        }
    }

    private suspend fun createNode(context: Context, hooks: PlatformHooks): NibbleNode {
        val tablet = context.resources.configuration.smallestScreenWidthDp >= 600
        val config = NibbleConfig(
            dataDir = File(context.noBackupFilesDir, "core").path,
            // What other devices call this one. Taken anew at each start: the app has no rename.
            name = Settings.Global.getString(context.contentResolver, Settings.Global.DEVICE_NAME)
                ?.takeIf { it.isNotBlank() } ?: Build.MODEL,
            kind = if (tablet) DeviceKind.TABLET else DeviceKind.PHONE,
            logLevel = LogLevel.INFO,
        )
        return NibbleNode.create(
            config,
            KeystoreSecretStore(context),
            hooks,
            AndroidStorage(context),
            SharedTrees(context),
        )
    }

    /** The network from [wifi], discovery from [nsd]. */
    private class ServiceHooks(wifi: WifiInterfaces, private val nsd: Nsd) : PlatformHooks by wifi {
        override fun setDiscoveryAdvertisement(instance: AdvertisedInstance?) =
            nsd.postAdvertisement(instance)

        override fun setDiscoveryBrowsing(on: Boolean) = nsd.postBrowsing(on)

        override fun setPairingAdvertisement(advertisement: PairingAdvertisement?) =
            nsd.postPairingAdvertisement(advertisement)

        override fun setPairingBrowsing(on: Boolean) = nsd.postPairingBrowsing(on)
    }

    /** UP: the node runs, on the network or silent. */
    private enum class Phase { STARTING, NO_WIFI, UP, FAILED }

    /**
     * A node and everything that lives exactly as long as it does. The node is stopped and
     * started again when the Wi-Fi network or address changes; it listens nowhere without one.
     */
    private class Session(
        private val context: Context,
        val node: NibbleNode,
        private val wifi: WifiInterfaces,
        val nsd: Nsd,
        private val clipboard: ClipboardWriter,
    ) {
        private val scope: CoroutineScope = MainScope()
        private var screen: BroadcastReceiver? = null
        private var peers: Job
        private var events: Job
        private var states: Job
        private val found: Job
        private val files = FileNotices(context)
        private val questions: Job
        private val moves: Job
        private val notices = ClipNotices(context)
        private val held: Job
        private val names = WifiNames(context) { wake.trySend(Unit) }
        private var rule = Rule(ListenPolicy.OPEN)
        private var location: BroadcastReceiver? = null
        private var blocked = localNetworkBlocked(context)
        private var phase = Phase.STARTING

        /** What the core was last started for. */
        private var applied: WifiTarget? = null
        private var followed = false

        /** At most one automatic retry of a failed start waits. */
        private var retry: Job? = null
        private var retryDue = false
        private val retryDelay = Backoff(RETRY_MS, RETRY_MAX_MS)

        val running: Boolean get() = phase == Phase.UP

        init {
            mutableChangeable.value = true
            scope.launch(start = CoroutineStart.UNDISPATCHED) {
                node.diagnostics.collect {
                    when (it) {
                        is NodeDiagnostic.LogLine -> log(it)
                        is NodeDiagnostic.Reported -> mutableProblems.update { old -> old.after(it.event) }
                    }
                }
            }
            events = scope.launch(start = CoroutineStart.UNDISPATCHED) {
                node.events.collect(::event)
            }
            peers = scope.launch(start = CoroutineStart.UNDISPATCHED) {
                node.peers.collect {
                    it.forEach { peer -> known[peer.id] = peer }
                    mutablePeers.value = it
                    // A lost connection shows in the transfers only when asked.
                    refreshTransfers()
                    nsd.peers(it)
                    if (running) show()
                }
            }
            questions = scope.launch(start = CoroutineStart.UNDISPATCHED) {
                node.fileEvents.collect(::fileEvent)
            }
            moves = scope.launch(start = CoroutineStart.UNDISPATCHED) {
                // Changes come several times a second: the notification follows once a second.
                node.fileChanges.collect {
                    refreshTransfers()
                    files.progress(
                        mutableTransfers.value.filter { it.phase == FilePhase.Running },
                        ::deviceName,
                    )
                    delay(PROGRESS_MS)
                }
            }
            held = scope.launch(start = CoroutineStart.UNDISPATCHED) {
                node.waitingClips.collect {
                    mutableWaiting.value = it
                    notices.show(it, ::deviceName)
                }
            }
            found = scope.launch(start = CoroutineStart.UNDISPATCHED) {
                node.pairingDevices.collect { mutableFound.value = it }
            }
            nsd.report = {
                try {
                    node.onDiscovery(it)
                } catch (_: IllegalStateException) {
                    // The node is closing.
                }
            }
            wifi.onChange = {
                if (wifi.target == applied) {
                    nsd.network = applied?.network
                    if (running) {
                        applyWhere(applied)
                        node.onNetwork(NetworkEvent.Changed)
                    }
                } else {
                    // At once: what is advertised or browsed there is out of date.
                    nsd.network = null
                }
                wake.trySend(Unit)
            }
            states = scope.launch { node.status.collect(::status) }
            watchLocation()
            watchScreen()
        }

        private fun refreshTransfers() {
            val now = try {
                node.fileTransfers()
            } catch (_: IllegalStateException) {
                return // The node is closing.
            }
            // Ours have no names until the files have been looked at.
            mutableTransfers.value = now.filter { t -> t.names.any { it.isNotEmpty() } }
            files.stillAsked(now.filter { it.phase == FilePhase.Asking }.map { it.id }.toSet())
        }

        fun refreshNotices() = notices.refresh(::deviceName)

        private fun deviceName(id: String): String {
            val peer = known[id]
            return context.resources.shownName(
                peer?.name.orEmpty(),
                peer?.kind ?: DeviceKind.UNSPECIFIED,
            )
        }

        private fun fileEvent(event: FileEvent) {
            when (event) {
                is FileEvent.Asked -> files.ask(event.transfer, deviceName(event.transfer.peer))
                is FileEvent.Ended -> {
                    val outcome = Outcome.of(event.transfer) ?: return
                    copies.remove(outcome.id)?.delete()
                    refreshTransfers()
                    if (!outcome.cancelledHere) mutableOutcome.value = outcome
                    files.ended(outcome, deviceName(outcome.peer))
                }
                is FileEvent.Progress -> Unit // Not among these.
            }
        }

        /** While up: silent and open alternate, and opening may fail, which ends the run. */
        private fun status(status: CoreStatus) {
            if (phase != Phase.UP) return
            if (status is CoreStatus.StartFailed || status == CoreStatus.Stopped) {
                // Not during our own stop: the phase is another one then.
                phase = Phase.FAILED
                retryLater()
            }
            show()
        }

        /** Tells the node where to sync, for [target]. */
        private fun applyWhere(target: WifiTarget?) {
            val where = whereToSync(context)
            val access = if (where == Where.CHOSEN) locationAccess(context) else LocationAccess.OK
            names.watch(where == Where.CHOSEN && access == LocationAccess.OK)
            val name = target?.let { names.name(it.network) }
            mutableNetworkName.value = name
            rule = rule(where, access, name, chosenNetworks(context))
            node.setListenPolicy(rule.policy)
        }

        /** Location switched on or off. A grant is noticed when the app is resumed. */
        private fun watchLocation() {
            val receiver = object : BroadcastReceiver() {
                override fun onReceive(context: Context, intent: Intent) {
                    wake.trySend(Unit)
                }
            }
            context.registerReceiver(receiver, IntentFilter(LocationManager.MODE_CHANGED_ACTION))
            location = receiver
        }

        /**
         * Brings the core to the current network. A failed start is tried again after a growing
         * delay, when the network changes, and at once when [asked] by a request.
         */
        suspend fun follow(asked: Boolean) {
            checkAccess()
            // Flapping is let settle; a first start is not delayed.
            if (applied != null && wifi.target != applied) delay(SETTLE_MS)
            val again = phase == Phase.FAILED && (asked || retryDue)
            if (followed && wifi.target == applied && !again) {
                applyWhere(applied)
                show()
                return
            }
            followed = true
            // An automatic try keeps showing the failure until it has worked.
            val quiet = !asked && phase == Phase.FAILED && wifi.target == applied
            cancelRetry()
            if (mutablePairing.value.active) {
                mutablePairing.value = PairingState.Failed(PairingError.Stopped)
            }
            if (!quiet) phase = Phase.STARTING
            node.stopAndWait()
            val target = wifi.target
            if (target != applied) retryDelay.reset()
            applied = target
            // Before the start, so that nothing is announced where it must not be.
            applyWhere(target)
            if (target == null) {
                phase = Phase.NO_WIFI
                show()
                return
            }
            if (!quiet) show()
            // On a stopped core this only sets where the next start listens.
            node.onNetwork(NetworkEvent.Rebind(target.address))
            nsd.network = target.network
            val status = node.startAndWait()
            val up = status is CoreStatus.Started || status == CoreStatus.Silent
            phase = if (up) Phase.UP else Phase.FAILED
            if (!up) {
                if (status is CoreStatus.StartFailed) Log.e(TAG, "cannot start: ${status.error}")
                retryLater()
            } else {
                retryDelay.reset()
            }
            show()
        }

        private fun retryLater() {
            retry?.cancel()
            val millis = retryDelay.next()
            retry = scope.launch {
                delay(millis)
                retryDue = true
                wake.trySend(Unit)
            }
        }

        private fun cancelRetry() {
            retry?.cancel()
            retry = null
            retryDue = false
        }

        private fun show() {
            mutableState.value = when (phase) {
                Phase.STARTING -> SyncState.Starting
                Phase.NO_WIFI -> SyncState.NoWifi
                Phase.FAILED -> SyncState.Failed(Failure.NETWORK)
                Phase.UP -> if (node.status.value == CoreStatus.Silent) {
                    // Without a reason the node is about to open.
                    rule.silence?.let { SyncState.Silent(it, blocked) } ?: SyncState.Starting
                } else {
                    SyncState.Running(
                        node.peers.value.count { it.state == PeerState.CONNECTED },
                        blocked,
                    )
                }
            }
        }

        /** Revoking the permission kills the process, so this only has to notice a grant. */
        private fun checkAccess() {
            val now = localNetworkBlocked(context)
            val granted = blocked && !now
            blocked = now
            if (!granted) return
            nsd.allowed()
            // So that the core retries at once, not after its backoff.
            node.onNetwork(NetworkEvent.Changed)
            if (running) show()
        }

        private fun event(event: NodeEvent) {
            when (event) {
                // Not once "off" has been asked for, even if the node is not closed yet.
                is NodeEvent.RemoteClipReceived ->
                    clipboard.write(event.clip) { requests.value.on }
                is NodeEvent.ClearRequested -> event.clear.use { clipboard.clear(it.id()) }
                is NodeEvent.Pairing -> pairingUpdate(event.update)
                is NodeEvent.PeerRemoved ->
                    if (event.reason == RemovalReason.BY_PEER) removedBy(event.deviceId)
            }
        }

        private fun removedBy(deviceId: String) {
            val peer = known[deviceId]
            val name = context.resources.shownName(
                peer?.name.orEmpty(),
                peer?.kind ?: DeviceKind.UNSPECIFIED,
            )
            Removals.add(context, deviceId, name)
        }

        private fun pairingUpdate(update: PairingUpdate) {
            // Paired again: what was said about its removal is out of date.
            when (update) {
                is PairingUpdate.Paired -> Removals.dismiss(context, update.info.deviceId)
                is PairingUpdate.InitiatorSucceeded -> Removals.dismiss(context, update.info.deviceId)
                else -> Unit
            }
            val state = mutablePairing.value
            // A window that opened after the user had left: close it again.
            val opened = update is PairingUpdate.WindowOpened || update is PairingUpdate.Code
            if (opened && !state.active) cancelPairing()
            val next = state.after(update, SystemClock.elapsedRealtime())
            mutablePairing.value = next
            // The third wrong code closed our window: asked again, the core says how long to wait.
            if (state is PairingState.CodeWindow && next is PairingState.Opening) openPairingCode()
        }

        private fun watchScreen() {
            val receiver = object : BroadcastReceiver() {
                override fun onReceive(context: Context, intent: Intent) {
                    screen(intent.action != Intent.ACTION_SCREEN_OFF)
                    // Their text shows only while the phone is unlocked.
                    refreshNotices()
                }
            }
            val filter = IntentFilter(Intent.ACTION_SCREEN_ON)
            filter.addAction(Intent.ACTION_SCREEN_OFF)
            filter.addAction(Intent.ACTION_USER_PRESENT)
            context.registerReceiver(receiver, filter)
            screen = receiver
            screen(context.getSystemService(PowerManager::class.java).isInteractive)
        }

        private fun screen(on: Boolean) {
            node.setKeepAlive(keepAliveSeconds(on))
            nsd.screenOn = on
        }

        suspend fun close() {
            cancelRetry()
            screen?.let(context::unregisterReceiver)
            location?.let(context::unregisterReceiver)
            names.watch(false)
            mutableNetworkName.value = null
            wifi.onChange = null
            wifi.unregister()
            nsd.close()
            // Its peers change while it closes: that must not show as running again.
            peers.cancel()
            events.cancel()
            states.cancel()
            found.cancel()
            questions.cancel()
            moves.cancel()
            files.clear()
            held.cancel()
            notices.clear()
            mutableWaiting.value = emptyList()
            mutableTransfers.value = emptyList()
            mutableFolder.value = null
            mutableShared.value = null
            mutableFound.value = emptyList()
            mutableChangeable.value = false
            clipboard.stop()
            mutablePeers.value = mutablePeers.value.map { it.copy(state = PeerState.OFFLINE) }
            if (mutablePairing.value.active) {
                mutablePairing.value = PairingState.Failed(PairingError.Stopped)
            }
            node.close()
            copies.clear()
            withContext(Dispatchers.IO) { Copies.clean(context) }
            scope.cancel()
        }
    }

    private fun log(line: NodeDiagnostic.LogLine) {
        val priority = when (line.level) {
            LogLevel.ERROR -> Log.ERROR
            LogLevel.WARN -> Log.WARN
            LogLevel.INFO -> Log.INFO
            else -> Log.DEBUG
        }
        Log.println(priority, CORE_TAG, line.message)
    }
}

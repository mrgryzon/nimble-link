// SPDX-License-Identifier: GPL-3.0-or-later
package io.github.mrgryzon.nibble.core

import io.github.mrgryzon.nibble.core.ffi.BrowseFailure
import io.github.mrgryzon.nibble.core.ffi.BrowseResult
import io.github.mrgryzon.nibble.core.ffi.CopyFile
import io.github.mrgryzon.nibble.core.ffi.CoreStatus
import io.github.mrgryzon.nibble.core.ffi.DeviceIdentity
import io.github.mrgryzon.nibble.core.ffi.Diagnostics
import io.github.mrgryzon.nibble.core.ffi.DiscoveryEvent
import io.github.mrgryzon.nibble.core.ffi.FfiException
import io.github.mrgryzon.nibble.core.ffi.FileEvent
import io.github.mrgryzon.nibble.core.ffi.FileSource
import io.github.mrgryzon.nibble.core.ffi.FileStorage
import io.github.mrgryzon.nibble.core.ffi.FileTransfer
import io.github.mrgryzon.nibble.core.ffi.FolderSharing
import io.github.mrgryzon.nibble.core.ffi.ItemId
import io.github.mrgryzon.nibble.core.ffi.SharedFolder
import io.github.mrgryzon.nibble.core.ffi.ListenPolicy
import io.github.mrgryzon.nibble.core.ffi.LocalClip
import io.github.mrgryzon.nibble.core.ffi.NetworkEvent
import io.github.mrgryzon.nibble.core.ffi.NibbleConfig
import io.github.mrgryzon.nibble.core.ffi.NibbleCore
import io.github.mrgryzon.nibble.core.ffi.PairingDevice
import io.github.mrgryzon.nibble.core.ffi.PeerGrants
import io.github.mrgryzon.nibble.core.ffi.PeerGrantsChange
import io.github.mrgryzon.nibble.core.ffi.PeerInfo
import io.github.mrgryzon.nibble.core.ffi.PlatformHooks
import io.github.mrgryzon.nibble.core.ffi.SecretStore
import io.github.mrgryzon.nibble.core.ffi.Settings
import io.github.mrgryzon.nibble.core.ffi.SubmitResult
import io.github.mrgryzon.nibble.core.ffi.WaitingClip
import kotlin.coroutines.cancellation.CancellationException
import kotlin.time.Duration.Companion.seconds
import kotlinx.coroutines.CompletableDeferred
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.NonCancellable
import kotlinx.coroutines.flow.SharedFlow
import kotlinx.coroutines.flow.StateFlow
import kotlinx.coroutines.flow.asSharedFlow
import kotlinx.coroutines.flow.asStateFlow
import kotlinx.coroutines.flow.first
import kotlinx.coroutines.sync.Mutex
import kotlinx.coroutines.sync.withLock
import kotlinx.coroutines.withContext
import kotlinx.coroutines.withTimeoutOrNull

private val STOP_TIMEOUT = 3.seconds

/**
 * The Nibble Link core of this device: one per data directory, owned by the foreground service.
 *
 * Every function except [create] and [close] returns at once. The event flows do not replay, so
 * the owner collects [events] and [diagnostics] **before** it calls [start]. A slow collector
 * loses the oldest entries and never holds up the core.
 *
 * After [close], every function throws [IllegalStateException]; the flows stay readable.
 */
class NibbleNode private constructor(
    private val core: NibbleCore,
    private val listener: NodeListener,
) {
    val status: StateFlow<CoreStatus> = listener.status.asStateFlow()

    /** The paired devices and their state. */
    val peers: StateFlow<List<PeerInfo>> = listener.peers.asStateFlow()

    /**
     * What waits until the user takes or discards it, the oldest first: at most one item for
     * each device set to `ReceiveMode.ASK`. **The text is private**: never log or store it.
     */
    val waitingClips: StateFlow<List<WaitingClip>> = listener.waitingClips.asStateFlow()

    val events: SharedFlow<NodeEvent> = listener.events.asSharedFlow()

    /** The devices that show a code, while [setPairingBrowsing] is on. **Untrusted.** */
    val pairingDevices: StateFlow<List<PairingDevice>> = listener.pairingDevices.asStateFlow()

    /** Apart from [events], so that a flood of log lines cannot push out a clip. */
    val diagnostics: SharedFlow<NodeDiagnostic> = listener.diagnostics.asSharedFlow()

    /** Questions about received files, and transfers that are over. **File names are private.** */
    val fileEvents: SharedFlow<FileEvent> = listener.fileEvents.asSharedFlow()

    /** Counts up with every change of a transfer: ask [fileTransfers] then. */
    val fileChanges: StateFlow<Long> = listener.fileChanges.asStateFlow()

    private val lock = Any()
    private var closed = false

    // Only changes of this reach the core, so that each forwarded start is answered once.
    private var wantRunning = false
    private var starts = 0

    private val closing = Mutex()
    private var destroyed = false

    private inline fun <T> call(block: NibbleCore.() -> T): T = synchronized(lock) {
        check(!closed) { "NibbleNode is closed" }
        core.block()
    }

    /** The result arrives in [status]. */
    fun start() = call {
        val answers = listener.answers.value
        // Asked to run and answered, but nothing runs: it failed.
        val failed = answers.answered == starts && !answers.up
        if (!wantRunning || failed) {
            wantRunning = true
            starts++
            start()
        }
    }

    fun stop() = call {
        if (wantRunning) {
            wantRunning = false
            stop()
        }
    }

    /**
     * [start], then the core's answer: `Started`, `Silent` or `StartFailed`. On a node that
     * runs already, what it is now.
     */
    suspend fun startAndWait(): CoreStatus {
        start()
        listener.answers.first { it.answered >= starts }
        return listener.status.value
    }

    /** [stop], then waits (a few seconds at most) until nothing runs any more. */
    suspend fun stopAndWait() {
        stop()
        awaitStopped()
    }

    // Every start answered and no run left: nothing runs any more.
    private suspend fun awaitStopped() {
        withTimeoutOrNull(STOP_TIMEOUT) {
            listener.answers.first { it.answered >= starts && !it.up }
        }
    }

    /**
     * Stops, waits for the core to say so and to save what was asked of it (a few seconds at
     * most each) and releases the data directory. Safe to call more than once.
     */
    suspend fun close() = withContext(NonCancellable) {
        closing.withLock {
            if (destroyed) return@withLock
            synchronized(lock) {
                closed = true
                if (wantRunning) core.stop()
                wantRunning = false
            }
            awaitStopped()
            // Also never started: an unpair or a setting may still be queued.
            withContext(Dispatchers.IO) { core.flush(STOP_TIMEOUT.inWholeSeconds.toUInt()) }
            core.destroy()
            destroyed = true
            listener.waitingClips.value = emptyList()
            // No answer comes for what still waits.
            synchronized(listener.browsing) {
                listener.browsing.values.toList().also { listener.browsing.clear() }
            }.forEach { it.complete(BrowseResult.Failed(BrowseFailure.UNREACHABLE)) }
        }
    }

    fun isRunning(): Boolean = call { isRunning() }

    fun identity(): DeviceIdentity = call { identity() }

    fun settings(): Settings = call { settings() }

    /** @throws FfiException */
    fun setSettings(settings: Settings) = call { setSettings(settings) }

    /** The link arrives as `PairingUpdate.WindowOpened`. @throws FfiException */
    fun openPairingWindow() = call { openPairingWindow() }

    /** Returns the handle of this attempt's updates. @throws FfiException */
    fun pairFromUri(uri: String): ULong = call { pairFromUri(uri) }

    /** The code arrives as `PairingUpdate.Code`. @throws FfiException */
    fun openPairingCode() = call { openPairingCode() }

    /** Fills [pairingDevices]: only while their list is on the screen. @throws FfiException */
    fun setPairingBrowsing(on: Boolean) {
        // Cleared on both edges: the core reports anew what it finds.
        listener.pairingDevices.value = emptyList()
        call { setPairingBrowsing(on) }
    }

    /**
     * One attempt with the typed [code] at the [addresses] of one device. Returns the handle of
     * its updates. @throws FfiException
     */
    fun pairFromCode(code: String, addresses: List<String>): ULong =
        call { pairFromCode(code, addresses) }

    fun cancelPairing() = call { cancelPairing() }

    /** @throws FfiException */
    fun unpair(deviceId: String) = call { unpair(deviceId) }

    /** @throws FfiException */
    fun setPeerGrants(deviceId: String, grants: PeerGrants) =
        call { setPeerGrants(deviceId, grants) }

    /** Only the grants that [change] names; quick changes do not undo each other. @throws FfiException */
    fun changePeerGrants(deviceId: String, change: PeerGrantsChange) =
        call { changePeerGrants(deviceId, change) }

    fun submitLocalClip(clip: LocalClip): SubmitResult = call { submitLocalClip(clip) }

    /** It arrives as [NodeEvent.RemoteClipReceived]. @throws FfiException.UnknownClip it is gone */
    fun takeClip(id: ItemId) = call { takeClip(id) }

    /** Its device is not told. @throws FfiException.UnknownClip it is gone */
    fun discardClip(id: ItemId) = call { discardClip(id) }

    /** For a pause: [stop] keeps them (except passwords), as it may only mean another network. */
    fun discardWaitingClips() = call { discardWaitingClips() }

    /** The image file of a waiting item; null for text, for passwords and when it is gone. */
    suspend fun waitingImage(id: ItemId): ByteArray? =
        withContext(Dispatchers.IO) { call { waitingImage(id) } }

    /** Returns the transfer's ID. Files for a device that is not connected wait. @throws FfiException */
    fun sendFiles(deviceId: String, files: List<FileSource>): ULong =
        call { sendFiles(deviceId, files.map(::GuardedSource)) }

    fun answerFiles(id: ULong, accept: Boolean) = call { answerFiles(id, accept) }

    fun cancelFiles(id: ULong) = call { cancelFiles(id) }

    /** The transfers that are not over. */
    fun fileTransfers(): List<FileTransfer> = call { fileTransfers() }

    /** Where received files go; null without a storage. */
    fun fileFolder(): String? = call { fileFolder() }

    /** Null: the default. Opens the folder, so not for the main thread. @throws FfiException */
    fun setFileFolder(folder: String?) = call { setFileFolder(folder) }

    /**
     * Shares a folder; what the [FolderSharing] given to [create] takes. Opens it, so not for
     * the main thread. @throws ShareException
     */
    fun shareFolder(folder: String): SharedFolder = call { shareFolder(folder) }

    /** False: no such folder. */
    fun unshareFolder(id: UInt): Boolean = call { unshareFolder(id) }

    fun sharedFolders(): List<SharedFolder> = call { sharedFolders() }

    /**
     * Looks into the shared folders of a device: [folder] 0 for the list of them, else one of
     * its IDs with [path] below it. **Names in the answer are untrusted and private.**
     * Cancelling the coroutine cancels the request. @throws FfiException
     */
    suspend fun browse(deviceId: String, folder: UInt, path: List<String>): BrowseResult {
        val answer = CompletableDeferred<BrowseResult>()
        // Locked until it is in the map, so that the answer cannot come before that.
        val id = synchronized(listener.browsing) {
            call { browse(deviceId, folder, path) }.also { listener.browsing[it] = answer }
        }
        try {
            return answer.await()
        } finally {
            if (synchronized(listener.browsing) { listener.browsing.remove(id) } != null) {
                synchronized(lock) { if (!closed) core.cancelBrowse(id) }
            }
        }
    }

    /** Copies files from a shared folder; returns the transfer's ID. @throws FfiException */
    fun copyFiles(deviceId: String, folder: UInt, path: List<String>, files: List<CopyFile>): ULong =
        call { copyFiles(deviceId, folder, path, files) }

    fun onDiscovery(event: DiscoveryEvent) = call { onDiscovery(event) }

    /** @throws FfiException */
    fun onNetwork(event: NetworkEvent) = call { onNetwork(event) }

    /** Where to sync; takes effect at once, and on a stopped node at the next start. */
    fun setListenPolicy(policy: ListenPolicy) = call { setListenPolicy(policy) }

    /** @throws FfiException */
    fun addManualAddress(deviceId: String?, address: String) =
        call { addManualAddress(deviceId, address) }

    fun setKeepAlive(seconds: UInt) = call { setKeepAlive(seconds) }

    /** A snapshot for the diagnostics screen. */
    fun snapshot(): Diagnostics = call { diagnostics() }

    companion object {
        /**
         * Loads the library and the state, off the caller's thread. Without [files], sending files
         * is not offered to any device, in either direction; without [folders], nothing can be
         * shared.
         *
         * @throws FfiException for example when the data directory is in use or [secrets] fails.
         */
        suspend fun create(
            config: NibbleConfig,
            secrets: SecretStore,
            hooks: PlatformHooks = NoHooks,
            files: FileStorage? = null,
            folders: FolderSharing? = null,
        ): NibbleNode {
            var node: NibbleNode? = null
            try {
                withContext(Dispatchers.IO) {
                    val listener = NodeListener()
                    val core = NibbleCore(
                        config,
                        GuardedSecrets(secrets),
                        GuardedHooks(hooks),
                        listener,
                        files?.let(::GuardedStorage),
                        folders?.let(::GuardedFolders),
                    )
                    listener.peers.value = core.peers()
                    node = NibbleNode(core, listener)
                }
            } catch (e: CancellationException) {
                // Cancelled after the core was built: do not keep the directory locked.
                node?.core?.destroy()
                throw e
            }
            return checkNotNull(node)
        }
    }
}

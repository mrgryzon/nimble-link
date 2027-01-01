// SPDX-License-Identifier: GPL-3.0-or-later
package io.github.mrgryzon.nibble.core

import com.sun.jna.Native
import io.github.mrgryzon.nibble.core.ffi.BrowseResult
import io.github.mrgryzon.nibble.core.ffi.ClearClip
import io.github.mrgryzon.nibble.core.ffi.CoreListener
import io.github.mrgryzon.nibble.core.ffi.CoreStatus
import io.github.mrgryzon.nibble.core.ffi.DiagnosticEvent
import io.github.mrgryzon.nibble.core.ffi.FileEvent
import io.github.mrgryzon.nibble.core.ffi.LogLevel
import io.github.mrgryzon.nibble.core.ffi.PairingDevice
import io.github.mrgryzon.nibble.core.ffi.PairingUpdate
import io.github.mrgryzon.nibble.core.ffi.PeerInfo
import io.github.mrgryzon.nibble.core.ffi.RemoteClip
import io.github.mrgryzon.nibble.core.ffi.RemovalReason
import io.github.mrgryzon.nibble.core.ffi.WaitingClip
import kotlinx.coroutines.CompletableDeferred
import kotlinx.coroutines.channels.BufferOverflow
import kotlinx.coroutines.flow.MutableSharedFlow
import kotlinx.coroutines.flow.MutableStateFlow
import kotlinx.coroutines.flow.update

/** What the app reacts to. */
sealed interface NodeEvent {
    /** Write it to the clipboard. */
    data class RemoteClipReceived(val clip: RemoteClip) : NodeEvent

    /** Clear the clipboard if it still holds this item. */
    data class ClearRequested(val clear: ClearClip) : NodeEvent

    data class PeerRemoved(val deviceId: String, val reason: RemovalReason) : NodeEvent

    data class Pairing(val update: PairingUpdate) : NodeEvent
}

/** Log lines and diagnostic events: no content, no secrets. */
sealed interface NodeDiagnostic {
    data class LogLine(val level: LogLevel, val message: String) : NodeDiagnostic

    data class Reported(val event: DiagnosticEvent) : NodeDiagnostic
}

/**
 * [answered]: how many starts the core has answered. [up]: a run goes on, from its first
 * `Started` or `Silent` to its `Stopped`; in it the two may alternate.
 */
internal data class Answers(val answered: Int = 0, val up: Boolean = false)

/**
 * The core's listener. It holds only flows, never the node or the core: Rust holds it, so a
 * reference back would keep both alive for ever (ADR 0002).
 *
 * The core calls from one native thread. `Native.detach(false)` keeps that thread attached to
 * the JVM instead of attaching and detaching it for every event.
 */
internal class NodeListener : CoreListener {
    val status = MutableStateFlow<CoreStatus>(CoreStatus.Stopped)
    val answers = MutableStateFlow(Answers())
    val peers = MutableStateFlow<List<PeerInfo>>(emptyList())
    val pairingDevices = MutableStateFlow<List<PairingDevice>>(emptyList())
    val waitingClips = MutableStateFlow<List<WaitingClip>>(emptyList())
    val fileChanges = MutableStateFlow(0L)

    // Apart from [events]: these hold file names, and progress must not push out a clip.
    val fileEvents = MutableSharedFlow<FileEvent>(
        extraBufferCapacity = 64,
        onBufferOverflow = BufferOverflow.DROP_OLDEST,
    )

    // No replay: a clip or a pairing link must not be kept.
    val events = MutableSharedFlow<NodeEvent>(
        extraBufferCapacity = 64,
        onBufferOverflow = BufferOverflow.DROP_OLDEST,
    )
    val diagnostics = MutableSharedFlow<NodeDiagnostic>(
        extraBufferCapacity = 256,
        onBufferOverflow = BufferOverflow.DROP_OLDEST,
    )

    override fun onStatus(status: CoreStatus) {
        Native.detach(false)
        this.status.value = status
        answers.update {
            when (status) {
                is CoreStatus.Started, is CoreStatus.Silent ->
                    if (it.up) it else Answers(it.answered + 1, up = true)
                // During a run (opening failed), `Stopped` follows and ends it.
                is CoreStatus.StartFailed -> if (it.up) it else it.copy(answered = it.answered + 1)
                is CoreStatus.Stopped -> it.copy(up = false)
            }
        }
    }

    override fun onRemoteClip(clip: RemoteClip) = emit(NodeEvent.RemoteClipReceived(clip))

    override fun onClearClip(clear: ClearClip) = emit(NodeEvent.ClearRequested(clear))

    override fun onWaitingClips(clips: List<WaitingClip>) {
        Native.detach(false)
        waitingClips.value = clips
    }

    override fun onPeerState(peer: PeerInfo) {
        Native.detach(false)
        peers.update { list ->
            if (list.any { it.id == peer.id }) {
                list.map { if (it.id == peer.id) peer else it }
            } else {
                list + peer
            }
        }
    }

    override fun onPeerRemoved(deviceId: String, reason: RemovalReason) {
        peers.update { list -> list.filterNot { it.id == deviceId } }
        emit(NodeEvent.PeerRemoved(deviceId, reason))
    }

    override fun onPairing(update: PairingUpdate) {
        Native.detach(false)
        when (update) {
            // In the order they were found; a changed one keeps its place.
            is PairingUpdate.DeviceFound -> pairingDevices.update { list ->
                if (list.any { it.instance == update.device.instance }) {
                    list.map { if (it.instance == update.device.instance) update.device else it }
                } else {
                    list + update.device
                }
            }
            is PairingUpdate.DeviceLost ->
                pairingDevices.update { list -> list.filterNot { it.instance == update.instance } }
            else -> emit(NodeEvent.Pairing(update))
        }
    }

    /** The requests to [NibbleNode.browse] that wait, by ID. Holds its own lock. */
    val browsing = mutableMapOf<ULong, CompletableDeferred<BrowseResult>>()

    override fun onBrowsed(id: ULong, result: BrowseResult) {
        Native.detach(false)
        synchronized(browsing) { browsing.remove(id) }?.complete(result)
    }

    override fun onFiles(event: FileEvent) {
        Native.detach(false)
        if (event !is FileEvent.Progress) fileEvents.tryEmit(event)
        fileChanges.update { it + 1 }
    }

    override fun onLog(level: LogLevel, message: String) =
        report(NodeDiagnostic.LogLine(level, message))

    override fun onDiagnostic(event: DiagnosticEvent) = report(NodeDiagnostic.Reported(event))

    private fun emit(event: NodeEvent) {
        Native.detach(false)
        events.tryEmit(event)
    }

    private fun report(diagnostic: NodeDiagnostic) {
        Native.detach(false)
        diagnostics.tryEmit(diagnostic)
    }
}

// SPDX-License-Identifier: GPL-3.0-or-later
package io.github.mrgryzon.nibble

import io.github.mrgryzon.nibble.core.ffi.DiagnosticEvent
import io.github.mrgryzon.nibble.core.ffi.PeerInfo
import io.github.mrgryzon.nibble.core.ffi.PeerState
import io.github.mrgryzon.nibble.core.ffi.PinFailureKind
import io.github.mrgryzon.nibble.core.ffi.SessionEnd
import io.github.mrgryzon.nibble.core.ffi.ReceiveMode
import io.github.mrgryzon.nibble.core.ffi.SendMode
import java.time.Instant
import java.time.ZoneId
import java.time.format.DateTimeFormatter
import java.util.Locale

/** "Why is it not syncing?": the one cause that comes first. In the order they are looked for. */
internal sealed interface Cause {
    data object SyncOff : Cause
    data object Starting : Cause
    data class Failed(val reason: Failure) : Cause
    data object NoWifi : Cause
    data object LocalNetwork : Cause
    data object NoDevices : Cause
    /** By "Where to sync". */
    data class Silent(val why: Silence) : Cause
    data object NoneConnected : Cause
    /** No connected device may get, or may send, anything. */
    data class Off(val send: Boolean, val receive: Boolean) : Cause
    /** Only a possible reason, so it comes last. */
    data object Battery : Cause
    /** As fine as [Fine], but the user chose to send by hand, or to be asked: said with it. */
    data class ByChoice(val byHand: Boolean, val ask: Boolean) : Cause
    data object Fine : Cause
}

internal fun cause(
    state: SyncState,
    localNetworkBlocked: Boolean,
    peers: List<PeerInfo>,
    batteryExempt: Boolean,
): Cause {
    val connected = peers.filter { it.state == PeerState.CONNECTED }
    val send = connected.none { it.grants.send != SendMode.NEVER }
    val receive = connected.none { it.grants.receive != ReceiveMode.NEVER }
    // Nothing goes, or arrives, by itself.
    val byHand = connected.none { it.grants.send == SendMode.AUTO }
    val ask = connected.none { it.grants.receive == ReceiveMode.AUTO }
    return when {
        state == SyncState.Stopped -> Cause.SyncOff
        state == SyncState.Starting -> Cause.Starting
        state is SyncState.Failed -> Cause.Failed(state.reason)
        state == SyncState.NoWifi -> Cause.NoWifi
        localNetworkBlocked -> Cause.LocalNetwork
        peers.isEmpty() -> Cause.NoDevices
        state is SyncState.Silent -> Cause.Silent(state.why)
        connected.isEmpty() -> Cause.NoneConnected
        send || receive -> Cause.Off(send, receive)
        !batteryExempt -> Cause.Battery
        byHand || ask -> Cause.ByChoice(byHand, ask)
        else -> Cause.Fine
    }
}

/** Why the last connection with a device ended or was not made. */
internal sealed interface LinkProblem {
    data class Ended(val reason: SessionEnd) : LinkProblem
    data class Pin(val kind: PinFailureKind) : LinkProblem
}

/** What [event] changes: by device ID. */
internal fun Map<String, LinkProblem>.after(event: DiagnosticEvent): Map<String, LinkProblem> =
    when (event) {
        is DiagnosticEvent.SessionUp -> this - event.peer
        is DiagnosticEvent.SessionDown -> this + (event.peer to LinkProblem.Ended(event.reason))
        is DiagnosticEvent.PinFailed ->
            event.peer?.let { this + (it to LinkProblem.Pin(event.kind)) } ?: this
        else -> this
    }

/** How long ago a device was seen. */
internal sealed interface Seen {
    data object Never : Seen
    data object JustNow : Seen
    data class Minutes(val count: Int) : Seen
    data class Hours(val count: Int) : Seen
    data class Days(val count: Int) : Seen
    data class On(val unix: Long) : Seen
}

private const val MINUTE = 60L
private const val HOUR = 60 * MINUTE
private const val DAY = 24 * HOUR

/** [then] and [now] in Unix seconds; a clock that was set back reads as "just now". */
internal fun seen(now: Long, then: Long?): Seen {
    if (then == null || then == 0L) return Seen.Never
    val ago = (now - then).coerceAtLeast(0)
    return when {
        ago < MINUTE -> Seen.JustNow
        ago < HOUR -> Seen.Minutes((ago / MINUTE).toInt())
        ago < DAY -> Seen.Hours((ago / HOUR).toInt())
        ago < 30 * DAY -> Seen.Days((ago / DAY).toInt())
        else -> Seen.On(then)
    }
}

/** A day, e.g. "3 March 2026"; null for 0 or nonsense. */
internal fun day(unix: Long, zone: ZoneId = ZoneId.systemDefault()): String? =
    if (unix <= 0 || unix > Instant.MAX.epochSecond) {
        null
    } else {
        DateTimeFormatter.ofPattern("d MMMM yyyy", Locale.ENGLISH)
            .format(Instant.ofEpochSecond(unix).atZone(zone))
    }

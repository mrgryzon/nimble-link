// SPDX-License-Identifier: GPL-3.0-or-later
package io.github.mrgryzon.nibble

import io.github.mrgryzon.nibble.core.ffi.FileAccess
import io.github.mrgryzon.nibble.core.ffi.DeviceKind
import io.github.mrgryzon.nibble.core.ffi.DiagnosticEvent
import io.github.mrgryzon.nibble.core.ffi.PeerGrants
import io.github.mrgryzon.nibble.core.ffi.PeerInfo
import io.github.mrgryzon.nibble.core.ffi.PeerState
import io.github.mrgryzon.nibble.core.ffi.PinFailureKind
import io.github.mrgryzon.nibble.core.ffi.SessionEnd
import io.github.mrgryzon.nibble.core.ffi.ReceiveMode
import io.github.mrgryzon.nibble.core.ffi.SendMode
import java.time.ZoneOffset
import org.junit.Assert.assertEquals
import org.junit.Assert.assertNull
import org.junit.Test

class StatusTest {
    private fun peer(state: PeerState, send: Boolean = true, receive: Boolean = true) = PeerInfo(
        id = "id",
        name = "PC",
        kind = DeviceKind.DESKTOP,
        fingerprint = "",
        fingerprintShort = "",
        state = state,
        lastSeenUnix = null,
        pairedAtUnix = 0u,
        files = FileAccess.SAVE,
        browse = false,
        mayBrowse = null,
        grants = PeerGrants(
            if (send) SendMode.AUTO else SendMode.NEVER,
            if (receive) ReceiveMode.AUTO else ReceiveMode.NEVER,
            sendSensitive = false,
            receiveSensitive = false,
        ),
    )

    private val running = SyncState.Running(0)
    private val offline = peer(PeerState.OFFLINE)
    private val connected = peer(PeerState.CONNECTED)

    private fun of(
        state: SyncState = running,
        blocked: Boolean = false,
        peers: List<PeerInfo> = listOf(connected),
        exempt: Boolean = true,
    ) = cause(state, blocked, peers, exempt)

    /** Everything that is wrong at once, so that each cause also shows that it comes first. */
    private fun worst(state: SyncState = running, blocked: Boolean = true, peers: List<PeerInfo> = emptyList()) =
        of(state, blocked, peers, exempt = false)

    @Test
    fun syncOff() = assertEquals(Cause.SyncOff, worst(SyncState.Stopped))

    @Test
    fun starting() = assertEquals(Cause.Starting, worst(SyncState.Starting))

    @Test
    fun failedWithItsReason() =
        assertEquals(Cause.Failed(Failure.IN_USE), worst(SyncState.Failed(Failure.IN_USE)))

    @Test
    fun noWifi() = assertEquals(Cause.NoWifi, worst(SyncState.NoWifi))

    @Test
    fun silent() {
        for (why in Silence.entries) {
            val state = SyncState.Silent(why)
            assertEquals(
                Cause.Silent(why),
                worst(state, blocked = false, peers = listOf(peer(PeerState.OFFLINE))),
            )
            // Without a device there is nothing to be silent towards.
            assertEquals(Cause.NoDevices, worst(state, blocked = false))
        }
    }

    @Test
    fun localNetworkMissing() = assertEquals(Cause.LocalNetwork, worst())

    @Test
    fun noDevices() = assertEquals(Cause.NoDevices, worst(blocked = false))

    @Test
    fun noneConnected() = assertEquals(
        Cause.NoneConnected,
        worst(blocked = false, peers = listOf(offline, peer(PeerState.UNCONFIRMED, false, false))),
    )

    @Test
    fun turnedOffForAllConnected() {
        fun with(vararg peers: PeerInfo) = of(peers = peers.toList() + offline, exempt = false)
        val connected = PeerState.CONNECTED
        assertEquals(Cause.Off(send = true, receive = true), with(peer(connected, false, false)))
        assertEquals(Cause.Off(send = true, receive = false), with(peer(connected, false, true)))
        assertEquals(Cause.Off(send = false, receive = true), with(peer(connected, true, false)))
        // One device each way is enough.
        assertEquals(Cause.Battery, with(peer(connected, false, true), peer(connected, true, false)))
    }

    @Test
    fun batteryOnlyWhenNothingElseIsWrong() {
        assertEquals(Cause.Battery, of(exempt = false))
        assertEquals(Cause.Fine, of())
    }

    private fun with(send: SendMode, receive: ReceiveMode) = connected.copy(
        grants = PeerGrants(send, receive, sendSensitive = false, receiveSensitive = false),
    )

    @Test
    fun byHandAndAskAreSaidButAreNoFault() {
        val byHand = with(SendMode.MANUAL, ReceiveMode.AUTO)
        val asks = with(SendMode.AUTO, ReceiveMode.ASK)
        assertEquals(Cause.ByChoice(byHand = true, ask = false), of(peers = listOf(byHand)))
        assertEquals(Cause.ByChoice(byHand = false, ask = true), of(peers = listOf(asks)))
        assertEquals(
            Cause.ByChoice(byHand = true, ask = true),
            of(peers = listOf(with(SendMode.MANUAL, ReceiveMode.ASK))),
        )
        // One device that does it by itself is enough.
        assertEquals(Cause.Fine, of(peers = listOf(byHand, asks)))
        // What may be wrong comes first.
        assertEquals(Cause.Battery, of(peers = listOf(byHand), exempt = false))
    }

    @Test
    fun theLastProblemOfADevice() {
        var problems = emptyMap<String, LinkProblem>()
        problems = problems.after(DiagnosticEvent.SessionDown("a", SessionEnd.TIMED_OUT))
        problems = problems.after(
            DiagnosticEvent.PinFailed("a", "192.0.2.1:1", PinFailureKind.REJECTED_BY_PEER),
        )
        // Without a device there is nothing to hang it on.
        problems = problems.after(
            DiagnosticEvent.PinFailed(null, "192.0.2.2:1", PinFailureKind.UNKNOWN_CLIENT),
        )
        assertEquals(mapOf("a" to LinkProblem.Pin(PinFailureKind.REJECTED_BY_PEER)), problems)
        assertEquals(
            emptyMap<String, LinkProblem>(),
            problems.after(DiagnosticEvent.SessionUp("a", "192.0.2.1:1", weDialed = true)),
        )
    }

    @Test
    fun lastSeen() {
        val now = 1_800_000_000L
        fun ago(seconds: Long) = seen(now, now - seconds)
        assertEquals(Seen.Never, seen(now, null))
        assertEquals(Seen.Never, seen(now, 0))
        assertEquals(Seen.JustNow, ago(59))
        assertEquals(Seen.JustNow, ago(-500))
        assertEquals(Seen.Minutes(1), ago(60))
        assertEquals(Seen.Minutes(59), ago(3599))
        assertEquals(Seen.Hours(1), ago(3600))
        assertEquals(Seen.Hours(23), ago(86_399))
        assertEquals(Seen.Days(1), ago(86_400))
        assertEquals(Seen.Days(29), ago(30 * 86_400 - 1))
        assertEquals(Seen.On(now - 30 * 86_400), ago(30 * 86_400))
    }

    @Test
    fun days() {
        assertEquals("15 January 2027", day(1_800_000_000, ZoneOffset.UTC))
        assertNull(day(0, ZoneOffset.UTC))
        assertNull(day(Long.MAX_VALUE, ZoneOffset.UTC))
    }
}

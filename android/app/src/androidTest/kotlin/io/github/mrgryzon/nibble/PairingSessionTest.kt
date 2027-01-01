// SPDX-License-Identifier: GPL-3.0-or-later
package io.github.mrgryzon.nibble

import io.github.mrgryzon.nibble.core.ffi.PairFailure
import io.github.mrgryzon.nibble.core.ffi.PairingUpdate
import io.github.mrgryzon.nibble.core.ffi.PeerState
import io.github.mrgryzon.nibble.core.ffi.RejectReason
import io.github.mrgryzon.nibble.core.ffi.WindowEnd
import kotlin.time.Duration.Companion.seconds
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.delay
import kotlinx.coroutines.flow.first
import kotlinx.coroutines.runBlocking
import kotlinx.coroutines.withContext
import kotlinx.coroutines.withTimeout
import org.junit.After
import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertTrue
import org.junit.Before
import org.junit.Test

/** Pairing through [NodeRunner], as the screens do it. */
class PairingSessionTest {
    private var wanted = true
    private lateinit var other: OtherDevice

    @Before
    fun setUp() = runBlocking {
        requireLocalNetwork()
        wanted = syncWanted(context)
        assertStopped()
        request(true)
        assertRunning()
        other = OtherDevice.start()
    }

    @After
    fun tearDown() = runBlocking {
        // Also runs when setUp was skipped.
        if (!::other.isInitialized) return@runBlocking
        other.close()
        request(true)
        assertRunning()
        onMain {
            NodeRunner.dismissPairing()
            NodeRunner.peers.value.forEach { NodeRunner.unpair(it.id) }
        }
        await("no peers") { NodeRunner.peers.value.isEmpty() }
        saveSyncWanted(context, wanted)
        request(false)
        assertStopped()
    }

    private suspend fun <T> onMain(block: () -> T): T = withContext(Dispatchers.Main) { block() }

    private suspend inline fun <reified T : PairingState> state(): T {
        await(T::class.java.simpleName + ", is " + NodeRunner.pairing.value) {
            NodeRunner.pairing.value is T
        }
        return NodeRunner.pairing.value as T
    }

    private suspend fun ownCode(): String {
        onMain { NodeRunner.openPairingWindow() }
        return state<PairingState.Window>().link
    }

    private suspend fun assertPairedThenRemove() {
        await("connected") {
            NodeRunner.peers.value.any { it.id == other.id && it.state == PeerState.CONNECTED }
        }
        onMain {
            NodeRunner.dismissPairing()
            NodeRunner.unpair(other.id)
        }
        await("removed here") { NodeRunner.peers.value.isEmpty() }
        withTimeout(WAIT) { other.peers.first { it.isEmpty() } }
    }

    @Test
    fun theOtherDeviceUsesOurCode() = runBlocking {
        other.pair(ownCode())
        val paired = state<PairingState.Success>().info
        assertEquals(other.id, paired.deviceId)
        assertEquals("Test PC", paired.name)
        assertEquals(
            paired.ownFingerprintShort,
            other.next<PairingUpdate.InitiatorSucceeded>().info.peerFingerprintShort,
        )
        assertPairedThenRemove()
    }

    @Test
    fun weUseTheOtherDevicesLink() = runBlocking {
        val link = other.openWindow()
        onMain { NodeRunner.pair(link) }
        val paired = state<PairingState.Success>().info
        assertEquals(other.id, paired.deviceId)
        assertTrue(paired.peerConfirmed)
        assertPairedThenRemove()
    }

    private suspend fun failureWith(link: String): PairingState.Failed {
        onMain {
            NodeRunner.dismissPairing()
            NodeRunner.pair(link)
        }
        return state()
    }

    @Test
    fun linksThatDoNotWork() = runBlocking {
        val garbage = failureWith("nibble://pair?nonsense")
        assertEquals(PairingError.Link(PairFailure.InvalidLink), garbage.error)

        val own = ownCode()
        onMain { NodeRunner.closePairingWindow() }
        assertEquals(PairingState.WindowEnded(WindowEnd.CANCELLED), NodeRunner.pairing.value)
        assertEquals(PairingError.Link(PairFailure.OwnLink), failureWith(own).error)

        val link = other.openWindow()
        val secret = Regex("&s=[^&]*").find(link)!!.value
        val wrong = link.replace(secret, "&s=" + "A".repeat(22))
        assertEquals(
            PairingState.Failed(
                PairingError.Link(PairFailure.Rejected(RejectReason.AUTH_FAILED)),
                freshCode = true,
            ),
            failureWith(wrong),
        )

        // As after it expired: the window is gone.
        other.cancel()
        delay(500)
        assertTrue(failureWith(link).error is PairingError.Link)
        assertTrue(NodeRunner.peers.value.isEmpty())
    }

    @Test
    fun aClosedCodeCannotBeUsed() = runBlocking {
        val link = ownCode()
        onMain { NodeRunner.closePairingWindow() }
        delay(500)
        other.pair(link)
        other.next<PairingUpdate.InitiatorFailed>()
        assertEquals(PairingState.WindowEnded(WindowEnd.CANCELLED), NodeRunner.pairing.value)
        assertTrue(NodeRunner.peers.value.isEmpty())
    }

    @Test
    fun cancelling() = runBlocking {
        val link = other.openWindow()
        onMain {
            NodeRunner.pair(link)
            NodeRunner.dismissPairing()
            // Before the window is there.
            NodeRunner.openPairingWindow()
            NodeRunner.dismissPairing()
        }
        delay(1000)
        assertEquals(PairingState.Idle, NodeRunner.pairing.value)
        ownCode()
        Unit
    }

    @Test
    fun syncStopsDuringAnAttempt() = runBlocking {
        val stopped = PairingState.Failed(PairingError.Stopped)
        ownCode()
        request(false)
        assertStopped()
        assertEquals(stopped, NodeRunner.pairing.value)
        onMain {
            NodeRunner.dismissPairing()
            NodeRunner.openPairingWindow()
            assertEquals(stopped, NodeRunner.pairing.value)
            NodeRunner.pair("nibble://pair?x")
            NodeRunner.closePairingWindow()
            NodeRunner.unpair(other.id)
        }

        request(true)
        assertRunning()
        val link = other.openWindow()
        onMain {
            NodeRunner.dismissPairing()
            NodeRunner.pair(link)
            SyncService.stop(context)
        }
        await("stopped") { NodeRunner.node == null }
        // Either it was quick enough to finish, or it says why it did not.
        val end = NodeRunner.pairing.value
        assertTrue("$end", end == stopped || end is PairingState.Success)
        // And never the link.
        assertFalse(end.toString(), "nibble://" in end.toString())
    }
}

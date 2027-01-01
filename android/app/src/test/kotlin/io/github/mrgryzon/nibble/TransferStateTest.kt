// SPDX-License-Identifier: GPL-3.0-or-later
package io.github.mrgryzon.nibble

import io.github.mrgryzon.nibble.core.ffi.FailedFile
import io.github.mrgryzon.nibble.core.ffi.FileFailure
import io.github.mrgryzon.nibble.core.ffi.FilePhase
import io.github.mrgryzon.nibble.core.ffi.FileTransfer
import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertNull
import org.junit.Assert.assertTrue
import org.junit.Test

class TransferStateTest {
    private fun transfer(phase: FilePhase, incoming: Boolean = false, done: ULong = 0u) =
        FileTransfer(1u, "peer", incoming, listOf("a", "b"), 10u, done, 0u, null, phase)

    @Test
    fun whatATransferIsDoing() {
        val running = transfer(FilePhase.Running)
        assertEquals(Doing.SENDING, doing(running, true))
        // The core does not say when the connection is lost.
        assertEquals(Doing.WAITING_DEVICE, doing(running, false))
        assertEquals(Doing.RECEIVING, doing(transfer(FilePhase.Running, incoming = true), true))
        assertEquals(Doing.WAITING_ANSWER, doing(transfer(FilePhase.Waiting), true))
        assertEquals(Doing.SENDING, doing(transfer(FilePhase.Waiting, done = 5u), true))
        assertEquals(Doing.WAITING, doing(transfer(FilePhase.Waiting, incoming = true), true))
        assertEquals(Doing.WAITING_DEVICE, doing(transfer(FilePhase.Waiting), false))
        assertEquals(Doing.ASKING_HERE, doing(transfer(FilePhase.Asking, incoming = true), false))
    }

    @Test
    fun progressStaysInItsRange() {
        assertEquals(0f, progress(0u, 0u))
        assertEquals(0.5f, progress(5u, 10u))
        assertEquals(1f, progress(20u, 10u))
    }

    @Test
    fun anOutcomeNamesTheFilesThatFailed() {
        assertNull(Outcome.of(transfer(FilePhase.Running)))
        val ended = FilePhase.Ended(listOf("a"), listOf(FailedFile(1u, FileFailure.NO_SPACE)))
        val outcome = checkNotNull(Outcome.of(transfer(ended)))
        assertEquals(listOf("b" to FileFailure.NO_SPACE), outcome.failed)
        assertFalse(outcome.cancelledHere)
        val cancelled = FilePhase.Ended(emptyList(), listOf(FailedFile(0u, FileFailure.CANCELLED)))
        assertTrue(checkNotNull(Outcome.of(transfer(cancelled))).cancelledHere)
    }

    @Test
    fun beforeAndroid12ALockedPhoneDoesNotAccept() {
        assertFalse(mayAccept(30, locked = true))
        assertTrue(mayAccept(30, locked = false))
        // From there on the system asks for the unlock before the button does anything.
        assertTrue(mayAccept(31, locked = true))
    }

    private fun one(done: Long, id: ULong = 1u) = mapOf(id to done.toULong())

    @Test
    fun aByteNowAndThenDoesNotKeepThePhoneAwake() {
        val rule = AwakeRule()
        assertEquals(Awake.RENEW, rule.step(one(0), 0))
        // One byte every 25 s, below the stall limit.
        for (i in 1L..100) assertEquals(Awake.LEAVE, rule.step(one(i), i * 25_000))
    }

    @Test
    fun aSlowHonestTransferStaysAwake() {
        val rule = AwakeRule()
        var renewed = 0L
        assertEquals(Awake.RENEW, rule.step(one(0), 0))
        // 200 kB a second, told twice a second, for ten minutes.
        for (i in 1L..1200) {
            val now = i * 500
            if (rule.step(one(i * 100_000), now) == Awake.RENEW) renewed = now
            assertTrue(now - renewed < 60_000)
        }
    }

    @Test
    fun bytesOfAllTransfersCountAndOnlyNewOnes() {
        val rule = AwakeRule()
        // Found part of the way, as after a lost connection.
        assertEquals(Awake.RENEW, rule.step(one(5 * AWAKE_BYTES), 0))
        val two = mapOf(1uL to (5 * AWAKE_BYTES).toULong(), 2uL to 0uL)
        assertEquals(Awake.LEAVE, rule.step(two, 1))
        val half = AWAKE_BYTES / 2
        val moved = mapOf(1uL to (5 * AWAKE_BYTES + half).toULong(), 2uL to half.toULong())
        assertEquals(Awake.RENEW, rule.step(moved, 2))
    }

    @Test
    fun startingAgainAndAgainDoesNotKeepThePhoneAwake() {
        val rule = AwakeRule()
        assertEquals(Awake.RENEW, rule.step(one(0, 1u), 0))
        assertEquals(Awake.RELEASE, rule.step(emptyMap(), 1_000))
        assertEquals(Awake.LEAVE, rule.step(one(0, 2u), 2_000))
        assertEquals(Awake.RELEASE, rule.step(emptyMap(), 3_000))
        // Bytes still count.
        assertEquals(Awake.LEAVE, rule.step(one(0, 3u), 4_000))
        assertEquals(Awake.RENEW, rule.step(one(AWAKE_BYTES, 3u), 5_000))
        assertEquals(Awake.RELEASE, rule.step(emptyMap(), 6_000))
        assertEquals(Awake.RENEW, rule.step(one(0, 4u), AWAKE_START_MS))
    }
}

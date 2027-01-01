// SPDX-License-Identifier: GPL-3.0-or-later
package io.github.mrgryzon.nibble

import java.net.InetAddress
import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertNull
import org.junit.Assert.assertTrue
import org.junit.Test

class NetworkRulesTest {
    // Literals only: no name is looked up.
    private fun addresses(vararg ip: String) = ip.map { InetAddress.getByName(it) }

    private fun chosen(vararg ip: String, current: String? = null) =
        bindAddress(addresses(*ip), current)

    private fun text(ip: String) = InetAddress.getByName(ip).hostAddress

    @Test
    fun bindsTheFirstRoutableIpv4Address() {
        assertEquals(
            "192.0.2.7",
            chosen("fe80::1", "fd00::1", "169.254.1.1", "192.0.2.7", "192.0.2.8"),
        )
        assertEquals(text("fd00::1"), chosen("fe80::1", "169.254.1.1", "fd00::1", "2001:db8::1"))
        assertEquals(text("2001:db8::1"), chosen("2001:db8::1"))
        assertNull(chosen("fe80::1", "169.254.1.1", "127.0.0.1", "::1", "0.0.0.0"))
        assertNull(chosen())
    }

    @Test
    fun keepsTheCurrentAddressWhileItIsAmongTheBest() {
        assertEquals("192.0.2.8", chosen("192.0.2.7", "192.0.2.8", current = "192.0.2.8"))
        assertEquals("192.0.2.7", chosen("192.0.2.7", current = "192.0.2.8"))
        // IPv4 is better than the IPv6 address in use.
        assertEquals("192.0.2.7", chosen("fd00::1", "192.0.2.7", current = text("fd00::1")))
    }

    @Test
    fun browsesOnlyWhileThereIsSomeoneToFind() {
        fun browse(
            wanted: Boolean = true,
            onNetwork: Boolean = true,
            peerMissing: Boolean = true,
            screenOn: Boolean = true,
            recentChange: Boolean = false,
        ) = shouldBrowse(wanted, onNetwork, peerMissing, screenOn, recentChange)

        assertTrue(browse())
        assertTrue(browse(screenOn = false, recentChange = true))
        assertFalse(browse(screenOn = false))
        assertFalse(browse(wanted = false, recentChange = true))
        assertFalse(browse(onNetwork = false, recentChange = true))
        assertFalse(browse(peerMissing = false, recentChange = true))
    }

    @Test
    fun followsOnlyNamesThatCanBeATag() {
        assertTrue(isTagName("abcdefgh234567ab"))
        assertTrue(isTagName("ABCDEFGH234567AB"))
        assertTrue(isTagName("abcdefgh234567ab (2)"))
        assertFalse(isTagName("abcdefgh234567a"))
        assertFalse(isTagName("abcdefgh234567a1"))
        assertFalse(isTagName("abcdefgh 34567ab"))
        assertFalse(isTagName("abcdefgh234567aé"))
        assertFalse(isTagName("Printer"))
        assertFalse(isTagName(""))
    }

    @Test
    fun writesAddressesWithoutAZone() {
        assertEquals("192.0.2.7:49152", endpoint(addresses("192.0.2.7").single(), 49152))
        assertEquals("[${text("fd00::1")}]:1", endpoint(addresses("fd00::1").single(), 1))
        assertEquals("[${text("fe80::1")}]:1", endpoint(addresses("fe80::1%1").single(), 1))
    }

    @Test
    fun delaysDoubleUpToALimit() {
        val backoff = Backoff()
        val delays = List(11) { backoff.next() / 1000 }
        assertEquals(listOf<Long>(1, 2, 4, 8, 16, 32, 64, 128, 256, 300, 300), delays)
        backoff.reset()
        assertEquals(1000, backoff.next())
    }

    private val started = mutableListOf<Pair<String, Int>>()
    private val queue = ResolveQueue<String>(maxTries = 3, retryMillis = 500) { key, attempt ->
        started.add(key to attempt)
    }

    private fun keys() = started.map { it.first }

    private fun attempt() = started.last().second

    @Test
    fun resolvesOneAtATimeInOrder() {
        queue.add("a")
        queue.add("b")
        queue.add("c")
        queue.add("b")
        queue.add("a")
        assertEquals(listOf("a"), keys())
        queue.remove("b")
        queue.succeeded(attempt())
        assertEquals(listOf("a", "c"), keys())
        queue.add("d")
        assertEquals(listOf("a", "c"), keys())
        queue.clear()
        queue.add("e")
        assertEquals(listOf("a", "c", "e"), keys())
    }

    @Test
    fun aFailedResolveIsTriedAgainAtTheBackAFewTimes() {
        queue.add("a")
        queue.add("b")
        assertEquals(500L, queue.failed(attempt()))
        queue.add("a")
        // "a" waits behind "b".
        assertEquals(listOf("a", "b"), keys())
        queue.succeeded(attempt())
        assertEquals(1000L, queue.failed(attempt()))
        queue.add("a")
        assertNull(queue.failed(attempt()))
        assertEquals(listOf("a", "b", "a", "a"), keys())
    }

    @Test
    fun aLateOutcomeChangesNothing() {
        queue.add("a")
        queue.add("b")
        queue.add("c")
        val timedOut = attempt()
        queue.failed(timedOut)
        assertNull(queue.failed(timedOut))
        queue.succeeded(timedOut)
        assertEquals(listOf("a", "b"), keys())
        // Also when the same key is active again.
        queue.add("a")
        queue.succeeded(attempt())
        queue.succeeded(attempt())
        assertEquals(listOf("a", "b", "c", "a"), keys())
        assertNull(queue.failed(timedOut))
        queue.add("d")
        assertEquals(listOf("a", "b", "c", "a"), keys())
    }

    @Test
    fun aRemovedKeyIsNotTriedAgain() {
        queue.add("a")
        queue.add("b")
        queue.remove("a")
        // Its attempt still holds the queue.
        assertEquals(listOf("a"), keys())
        assertNull(queue.failed(attempt()))
        assertEquals(listOf("a", "b"), keys())
    }
}

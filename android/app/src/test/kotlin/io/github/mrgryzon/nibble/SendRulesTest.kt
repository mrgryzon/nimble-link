// SPDX-License-Identifier: GPL-3.0-or-later
package io.github.mrgryzon.nibble

import io.github.mrgryzon.nibble.core.ffi.SkipReason
import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertNull
import org.junit.Assert.assertTrue
import org.junit.Test

class SendRulesTest {
    private fun facts(
        vararg types: String = arrayOf("text/plain"),
        ownMarker: Boolean = false,
        sensitive: Boolean = false,
        excluded: Boolean = false,
    ) = ClipFacts(types.toList(), ownMarker, sensitive, excluded)

    @Test
    fun onlyTextAndImagesThatAreNotOursAreSent() {
        assertNull(skipReason(facts(), false))
        assertNull(skipReason(facts("text/plain", "text/html"), false))
        assertNull(skipReason(facts("image/png"), false))
        assertNull(skipReason(facts("text/plain", "image/png"), false))
        assertEquals(SkipReason.Sensitive, skipReason(facts("image/png", sensitive = true), false))
        assertEquals(SkipReason.OwnWrite, skipReason(facts("image/png", ownMarker = true), false))
        for (other in listOf(facts(types = arrayOf()), facts("application/pdf"), facts("video/mp4"))) {
            assertEquals(SkipReason.Empty, skipReason(other, true))
        }
        assertEquals(SkipReason.OwnWrite, skipReason(facts(ownMarker = true, sensitive = true), true))
        assertEquals(SkipReason.Excluded, skipReason(facts(excluded = true), true))
    }

    @Test
    fun sensitiveNeedsAGrant() {
        assertEquals(SkipReason.Sensitive, skipReason(facts(sensitive = true), false))
        assertNull(skipReason(facts(sensitive = true), true))
    }

    @Test
    fun onlyAFreshClipIsSentOnOpen() {
        val now = 1_000_000_000L
        assertTrue(isNewClip(now, handled = 0, now))
        assertTrue(isNewClip(now - 120_000, handled = 0, now))
        assertFalse(isNewClip(now - 120_001, handled = 0, now))
        assertFalse(isNewClip(now + 120_001, handled = 0, now))
        assertFalse(isNewClip(now - 1, handled = now - 1, now))
        assertFalse("no timestamp", isNewClip(0, handled = 0, now))
    }

    @Test
    fun saysWhatBecomesOfAnItem() {
        fun of(devices: Int, sensitive: Boolean = false, silent: Boolean = false) =
            delivery(devices, sensitive, image = false, silent = silent)
        assertEquals(SendResult.Sent(2), of(2))
        assertEquals(SendResult.Sent(1), of(1, sensitive = true))
        assertEquals(SendResult.Sent(1, image = true), delivery(1, false, image = true, silent = false))
        assertEquals(SendResult.Kept, of(0))
        assertEquals(SendResult.NoneConnected, of(0, sensitive = true))
        assertEquals(SendResult.Silent(kept = true), of(0, silent = true))
        assertEquals(SendResult.Silent(kept = false), of(0, sensitive = true, silent = true))
    }
}

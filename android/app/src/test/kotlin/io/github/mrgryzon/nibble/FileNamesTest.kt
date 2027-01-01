// SPDX-License-Identifier: GPL-3.0-or-later
package io.github.mrgryzon.nibble

import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertTrue
import org.junit.Test

class FileNamesTest {
    private val tag = "0123456789abcdef0123456789abcdef"

    @Test
    fun onlyTheCoresNamesArePartialNames() {
        assertTrue(isPartialName(".nibble-$tag-0.part"))
        assertTrue(isPartialName(".nibble-$tag-127.part"))
        listOf(
            "",
            "a.pdf",
            ".nibble-ab-0.part",
            ".nibble-$tag-.part",
            ".nibble-$tag-1234.part",
            "../.nibble-$tag-0.part",
            ".nibble-$tag-0.part (1)",
            ".nibble-${tag.uppercase()}-0.part",
        ).forEach { assertFalse(it, isPartialName(it)) }
    }

    @Test
    fun aNumberBehindTheExtensionIsNoticed() {
        assertTrue(keepsExtension("a.pdf", "a.pdf"))
        assertTrue(keepsExtension("a (1).pdf", "a.pdf"))
        assertTrue(keepsExtension("h (1).pdf", "H.PDF"))
        assertTrue(keepsExtension("x.tar (1).gz", "x.tar.gz"))
        assertTrue(keepsExtension("README (1)", "README"))
        assertFalse(keepsExtension("_.profile (1)", "_.profile"))
        assertFalse(keepsExtension("a.foo (1)", "a.foo"))
    }

    @Test
    fun longNamesAreCutInTheMiddle() {
        assertEquals("a.pdf", shortName("a.pdf", 20))
        val cut = shortName("a very long report about everything, final.pdf", 20)
        assertEquals(20, cut.length)
        assertTrue(cut, cut.startsWith("a very ") && cut.endsWith("final.pdf") && '…' in cut)
        val long = shortName("x".repeat(100) + ".webarchive", 24)
        assertTrue(long, long.endsWith(".webarchive") && long.length == 24)
        // Whole characters, and also with an extension longer than there is room for.
        val wide = shortName("😀".repeat(50), 10)
        assertEquals(10, wide.codePointCount(0, wide.length))
        assertEquals(wide, String(wide.toByteArray()))
        assertEquals(10, shortName("a." + "b".repeat(40), 10).length)
    }

    @Test
    fun treeFoldersAreShownByTheirPath() {
        assertEquals("Documents/In", folderPath("primary:Documents/In", "Card"))
        assertEquals("Card: In", folderPath("1234-ABCD:In", "Card"))
        assertEquals("Card", folderPath("1234-ABCD:", "Card"))
        assertEquals("primary:a", childId("primary:", "a"))
        assertEquals("primary:x/a", childId("primary:x", "a"))
    }
}

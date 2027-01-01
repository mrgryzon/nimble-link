// SPDX-License-Identifier: GPL-3.0-or-later
package io.github.mrgryzon.nibble

import org.junit.Assert.assertFalse
import org.junit.Assert.assertTrue
import org.junit.Test

class OwnAccessTest {
    @Test
    fun aDocumentIsComparedWithTheTree() {
        val tree = "primary:Documents/x"
        assertTrue(underTree(tree, "primary:Documents/x"))
        assertTrue(underTree(tree, "primary:Documents/x/a/b.txt"))
        // The file system ignores case, and "home" is Documents.
        assertTrue(underTree(tree, "primary:documents/X/a"))
        assertTrue(underTree(tree, "home:x/a"))
        assertTrue(underTree("home:x", "primary:Documents/x/a"))
        assertTrue(underTree("primary:", "primary:a"))
        // Cannot tell where that leads.
        assertTrue(underTree(tree, "primary:Download/../Documents/x/a"))

        assertFalse(underTree(tree, "primary:Documents/xy"))
        assertFalse(underTree(tree, "primary:Documents"))
        assertFalse(underTree(tree, "1234-ABCD:Documents/x/a"))
    }

    @Test
    fun onlyAnotherOwnersItemIsNotAskedAbout() {
        val own = "io.github.mrgryzon.nibble"
        assertTrue(mayBeOurItem(listOf(own), own))
        // Query failed or no such column; no row; several.
        assertTrue(mayBeOurItem(null, own))
        assertTrue(mayBeOurItem(emptyList(), own))
        assertTrue(mayBeOurItem(listOf("com.example", own), own))
        assertFalse(mayBeOurItem(listOf("com.example"), own))
        assertFalse(mayBeOurItem(listOf(null), own))
    }
}

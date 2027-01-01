// SPDX-License-Identifier: GPL-3.0-or-later
package io.github.mrgryzon.nibble

import io.github.mrgryzon.nibble.core.ffi.CopyFile
import io.github.mrgryzon.nibble.core.ffi.ListingEntry
import io.github.mrgryzon.nibble.core.ffi.PeerState
import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertNull
import org.junit.Assert.assertTrue
import org.junit.Test

class BrowseStateTest {
    private fun folder(name: String, id: UInt = 0u) = ListingEntry(name, true, 0u, 0, id)

    private fun file(name: String) = ListingEntry(name, false, 7u, 0, 0u)

    private fun listed(vararg entries: ListingEntry) = Shown.Listed(entries.toList(), false, 0u)

    /** Asked for the level in view, and answered. */
    private fun Browsing.with(vararg entries: ListingEntry): Browsing {
        val asked = ask()
        return asked.answer(asked.top.asked, listed(*entries))
    }

    @Test
    fun aFolderOpensBelowTheSharedOne() {
        val top = Browsing().with(folder("Scans", 9u))
        val shared = top.open(0)!!
        assertEquals(Level(9u, emptyList(), "Scans"), shared.top)
        val below = shared.with(file("a"), folder("2026")).open(1)!!
        assertEquals(9u, below.top.folder)
        assertEquals(listOf("2026"), below.top.path)
        assertEquals(2, below.depth)
        // A file is no folder, and there is nothing at 5.
        assertNull(shared.with(file("a")).open(0))
        assertNull(shared.with(file("a")).open(5))
        assertEquals("Scans", below.up()!!.top.name)
        assertNull(top.up())
    }

    @Test
    fun aLateAnswerChangesNothing() {
        val first = Browsing().ask()
        val second = first.ask()
        assertEquals(Shown.Loading, second.answer(first.top.asked, listed(file("old"))).top.shown)
        val done = second.answer(second.top.asked, listed(file("new")))
        assertEquals("new", done.top.entries.single().name)
        // Once only.
        assertEquals(done, done.answer(second.top.asked, Shown.Failed(Problem.BUSY)))
        // For a folder that was left: its number is not given out again.
        val inside = Browsing().with(folder("d", 1u)).open(0)!!.ask()
        val left = inside.up()!!
        val again = left.open(0)!!.ask()
        assertEquals(Shown.Loading, again.answer(inside.top.asked, listed(file("old"))).top.shown)
        // Nor after the connection went.
        val blocked = again.block(Problem.LOST)
        assertEquals(blocked, blocked.answer(again.top.asked, listed(file("old"))))
    }

    @Test
    fun onlyFilesAreChosenAndNotTooMany() {
        val entries = listOf(folder("sub")) + (0..MAX_FILES).map { file("f$it") }
        var state = Browsing().with(*entries.toTypedArray())
        assertTrue(state.top.hasFiles)
        assertTrue(state.toggle(0)!!.top.chosen.isEmpty())
        assertTrue(state.toggle(1)!!.toggle(1)!!.top.chosen.isEmpty())
        for (i in 1..MAX_FILES) state = state.toggle(i)!!
        assertNull(state.toggle(MAX_FILES + 1))
        assertEquals(MAX_FILES, state.top.chosen.size)
        assertEquals(CopyFile("f0", 7u), state.top.chosenFiles().first())
        assertTrue(state.clearChosen().top.chosen.isEmpty())
        assertTrue(state.ask().top.chosen.isEmpty())
        assertFalse(Browsing().with(folder("d")).top.hasFiles)
    }

    @Test
    fun whatKeepsAFolderFromBeingRead() {
        assertEquals(BrowseRow.OPEN, browseRow(PeerState.CONNECTED, true))
        assertEquals(BrowseRow.NOT_ALLOWED, browseRow(PeerState.CONNECTED, false))
        // An older version says nothing.
        assertEquals(BrowseRow.HIDDEN, browseRow(PeerState.CONNECTED, null))
        assertEquals(BrowseRow.NOT_CONNECTED, browseRow(PeerState.OFFLINE, null))
        assertEquals(BrowseRow.NOT_CONNECTED, browseRow(PeerState.UNCONFIRMED, true))
        assertNull(blocked(PeerState.CONNECTED, true))
        assertEquals(Problem.LOST, blocked(PeerState.OFFLINE, null))
        assertEquals(Problem.NOT_SHARED, blocked(PeerState.CONNECTED, false))
        // All that was read goes, and is read again when it comes back.
        val inside = Browsing().with(folder("d", 1u)).open(0)!!.with(file("a")).toggle(0)!!
        val gone = inside.block(Problem.NOT_SHARED)
        assertTrue(gone.levels.all { it.stale && it.entries.isEmpty() && it.chosen.isEmpty() })
        assertFalse(inside.up()!!.top.stale)
    }

    @Test
    fun namesAreShownOnOneLineWithTheirExtension() {
        assertEquals("afdp.exeb", shownName("a\u202efdp.exe\nb", "Unnamed"))
        assertEquals("Unnamed", shownName("\u200b", "Unnamed"))
        val long = shownName("x".repeat(250) + ".pdf", "Unnamed")
        assertTrue(long, long.length == 200 && long.endsWith(".pdf"))
    }

    @Test
    fun whatCannotBeShared() {
        assertEquals(Unsharable.ROOT, unsharable("primary:"))
        assertEquals(Unsharable.ROOT, unsharable("1234-ABCD:"))
        assertNull(unsharable("home:"))
        assertNull(unsharable("primary:Documents/Scans"))
        assertEquals(Unsharable.HIDDEN, unsharable("primary:Documents/.secret"))
        assertEquals(Unsharable.HIDDEN, unsharable("primary:.thumbnails/x"))
        for (name in listOf("a", "a:b", "a..", "ü ö")) assertTrue(name, isSharedName(name))
        for (name in listOf("", ".", "..", ".x", ".pending-1-a", "a/b", "a\\b")) {
            assertFalse(name, isSharedName(name))
        }
    }
}

// SPDX-License-Identifier: GPL-3.0-or-later
package io.github.mrgryzon.nibble

import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertTrue
import org.junit.Test

private const val US = "io.github.mrgryzon.nibble"

private fun line(message: String) = "         1700000000.123  1000  1234 E ClipboardService: $message"

private fun denial(app: String) =
    line("Denying clipboard access to $app, application is not in focus nor is it a system service for user 0")

private fun cut(vararg chunks: String): List<String> {
    val found = mutableListOf<String>()
    val lines = Lines(found::add)
    chunks.forEach { lines.add(it.toCharArray(), it.length) }
    return found
}

private val all = AutoInputs(
    enabled = true,
    tested = true,
    syncOn = true,
    readLogs = true,
    overlay = true,
)

class AutoRulesTest {
    @Test
    fun aDenialOfUsMatches() {
        assertTrue(isDenial(denial(US), US))
        assertTrue(isDenial(line("Denying clipboard access to $US"), US))
    }

    @Test
    fun otherNamesAndWordingsDoNot() {
        for (app in listOf("$US.debug", "${US}x", "x$US", "com.example.keyboard", "io.github.mrgryzon")) {
            assertFalse(app, isDenial(denial(app), US))
        }
        assertFalse(isDenial(line("Allowing clipboard access to $US"), US))
        assertFalse(isDenial(line("$US pasted from your clipboard"), US))
        assertFalse(isDenial("E SomethingElse: Denying clipboard access to $US, x", US))
        assertFalse(isDenial(line("Denying clipboard access to "), US))
        assertFalse(isDenial("", US))
        assertFalse(isDenial("--------- beginning of main", US))
    }

    @Test
    fun linesAreCutAcrossReads() {
        assertEquals(listOf("one", "", "two"), cut("on", "e\n\ntw", "o\nthree"))
    }

    @Test
    fun aHugeLineIsDroppedAndTheNextOneIsRead() {
        val huge = "x".repeat(MAX_LINE_CHARS)
        assertEquals(listOf(huge, "after"), cut("$huge\n${huge}y", "y".repeat(100_000), "\nafter\n"))
        // Nothing hides behind the limit.
        assertEquals(emptyList<String>(), cut("y".repeat(MAX_LINE_CHARS + 1) + denial(US) + "\n"))
    }

    @Test
    fun brokenInputDoesNotMatch() {
        val broken = cut("\u0000\uFFFD\r\nDenying clipboard\naccess to $US\n")
        assertEquals(3, broken.size)
        assertTrue(broken.none { isDenial(it, US) })
    }

    @Test
    fun theLinesOfOneCopyGiveOneRead() {
        val limit = ReadLimit()
        assertTrue(limit.accept(1_000))
        assertFalse(limit.accept(1_000))
        assertFalse(limit.accept(1_000 + DEBOUNCE_MS - 1))
        assertTrue(limit.accept(1_000 + DEBOUNCE_MS))
    }

    @Test
    fun anAppThatWritesAllTheTimeIsLimited() {
        val limit = ReadLimit()
        val times = (0L until 200).map { it * DEBOUNCE_MS }
        assertEquals(LIMIT_READS, times.count { it < LIMIT_WINDOW_MS && limit.accept(it) })
        assertFalse(limit.accept(LIMIT_WINDOW_MS - 1))
        // The first one has left the window.
        assertTrue(limit.accept(LIMIT_WINDOW_MS))
        assertFalse(limit.accept(LIMIT_WINDOW_MS + 1))
    }

    @Test
    fun theStateSaysWhatIsFirstMissing() {
        fun state(inputs: AutoInputs, child: Child = Child.NONE) = autoState(inputs, child)
        assertEquals(AutoState.OFF, state(AutoInputs(), Child.READY))
        assertEquals(AutoState.SYNC_OFF, state(all.copy(syncOn = false, readLogs = false)))
        assertEquals(AutoState.NO_PERMISSION, state(all.copy(readLogs = false)))
        assertEquals(AutoState.NO_PERMISSION, state(all.copy(overlay = false)))
        assertEquals(AutoState.NEEDS_TEST, state(all.copy(tested = false), Child.READY))
        assertEquals(AutoState.PAUSED, state(all))
        assertEquals(AutoState.STARTING, state(all, Child.STARTING))
        assertEquals(AutoState.BLIND, state(all, Child.BLIND))
        assertEquals(AutoState.ACTIVE, state(all, Child.READY))
    }

    @Test
    fun onlyWhatTheUserHasToSeeAsksForHim() {
        assertEquals(
            listOf(AutoState.NO_PERMISSION, AutoState.NEEDS_TEST, AutoState.PAUSED, AutoState.BLIND),
            AutoState.entries.filter { it.needsUser },
        )
    }

    @Test
    fun aChildOnlyWithEverythingThere() {
        assertTrue(wantsChild(all))
        assertFalse(wantsChild(all.copy(enabled = false)))
        assertFalse(wantsChild(all.copy(tested = false)))
        assertFalse(wantsChild(all.copy(syncOn = false)))
        assertFalse(wantsChild(all.copy(readLogs = false)))
        assertFalse(wantsChild(all.copy(overlay = false)))
        // A test needs neither the switch nor an earlier pass.
        val test = all.copy(enabled = false, tested = false, testing = true)
        assertTrue(wantsChild(test))
        assertFalse(wantsChild(test.copy(syncOn = false)))
        assertFalse(wantsChild(test.copy(readLogs = false)))
    }

    @Test
    fun fromAndroid13OnlyWithTheFocus() {
        assertTrue(maySpawn(30, focused = false))
        assertTrue(maySpawn(32, focused = false))
        assertFalse(maySpawn(33, focused = false))
        assertFalse(maySpawn(37, focused = false))
        assertTrue(maySpawn(37, focused = true))
    }

    /** Sending on open and automatic sending share what has been looked at. */
    @Test
    fun aClipThatWasHandledIsNotNew() {
        assertTrue(isNewClip(timestamp = 5_000, handled = 4_000, now = 5_100))
        assertFalse(isNewClip(timestamp = 5_000, handled = 5_000, now = 5_100))
    }

    @Test
    fun theCommandsNameThePackage() {
        val commands = adbCommands(US)
        assertEquals(3, commands.size)
        assertTrue(commands.all { it.startsWith("adb shell ") && US in it })
    }
}

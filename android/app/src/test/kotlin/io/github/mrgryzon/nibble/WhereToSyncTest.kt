// SPDX-License-Identifier: GPL-3.0-or-later
package io.github.mrgryzon.nibble

import io.github.mrgryzon.nibble.core.ffi.ListenPolicy
import org.junit.Assert.assertEquals
import org.junit.Assert.assertNull
import org.junit.Test

private const val HOME = "\"home\""

class WhereToSyncTest {
    private fun chosen(
        name: String? = HOME,
        list: Set<String> = setOf(HOME),
        access: LocationAccess = LocationAccess.OK,
    ) = rule(Where.CHOSEN, access, name, list)

    @Test
    fun everyAndFoundNeedNeitherNameNorLocation() {
        for (access in LocationAccess.entries) {
            assertEquals(Rule(ListenPolicy.OPEN), rule(Where.EVERY, access, null, emptySet()))
            assertEquals(
                Rule(ListenPolicy.OPEN_WHEN_SEEN, Silence.WAITING),
                rule(Where.FOUND, access, null, emptySet()),
            )
        }
    }

    @Test
    fun chosenIsOpenOnlyOnAListedNetwork() {
        val elsewhere = Rule(ListenPolicy.SILENT, Silence.NOT_CHOSEN)
        assertEquals(Rule(ListenPolicy.OPEN), chosen())
        assertEquals(elsewhere, chosen(name = "\"cafe\""))
        assertEquals(elsewhere, chosen(name = null))
        assertEquals(elsewhere, chosen(list = emptySet()))
    }

    @Test
    fun chosenWithoutAccessIsSilentAndSaysWhich() {
        assertEquals(
            Rule(ListenPolicy.SILENT, Silence.NO_PERMISSION),
            chosen(access = LocationAccess.NO_PERMISSION),
        )
        assertEquals(
            Rule(ListenPolicy.SILENT, Silence.LOCATION_OFF),
            chosen(access = LocationAccess.OFF),
        )
    }

    @Test
    fun aNameThatWasNotToldIsNone() {
        for (none in listOf(null, "", "\"\"", "<unknown ssid>", "0x")) assertNull(wifiName(none))
        assertEquals(HOME, wifiName(HOME))
        assertEquals("c0ffee", wifiName("c0ffee"))
    }

    @Test
    fun aNameIsShownWithoutQuotesAndHiddenCharacters() {
        assertEquals("home", shownWifiName(HOME))
        assertEquals("a \"b\"", shownWifiName("\"a \"b\"\u202E\n\""))
        assertEquals(64, shownWifiName("\"${"x".repeat(100)}\"").length)
    }

    @Test
    fun eachSilenceSaysSomethingElse() {
        assertEquals(Silence.entries.size, Silence.entries.map { it.text }.toSet().size)
    }
}

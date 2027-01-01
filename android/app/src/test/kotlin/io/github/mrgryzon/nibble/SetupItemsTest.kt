// SPDX-License-Identifier: GPL-3.0-or-later
package io.github.mrgryzon.nibble

import io.github.mrgryzon.nibble.SetupItem.AUTOSTART
import io.github.mrgryzon.nibble.SetupItem.BATTERY
import io.github.mrgryzon.nibble.SetupItem.LOCAL_NETWORK
import io.github.mrgryzon.nibble.SetupItem.NOTIFICATIONS
import io.github.mrgryzon.nibble.SetupItem.TILE
import org.junit.Assert.assertEquals
import org.junit.Test

class SetupItemsTest {
    private fun items(
        sdk: Int = 37,
        localNetwork: Boolean = false,
        notifications: Boolean = false,
        exempt: Boolean = false,
        manufacturer: String = "Xiaomi",
        dismissed: Set<SetupItem> = emptySet(),
    ) = setupItems(sdk, localNetwork, notifications, exempt, manufacturer, dismissed)

    @Test
    fun eachSdkHasItsEntriesInOrder() {
        assertEquals(listOf(BATTERY, AUTOSTART), items(sdk = 30))
        assertEquals(listOf(NOTIFICATIONS, BATTERY, AUTOSTART, TILE), items(sdk = 33))
        assertEquals(listOf(NOTIFICATIONS, BATTERY, AUTOSTART, TILE), items(sdk = 36))
        assertEquals(listOf(LOCAL_NETWORK, NOTIFICATIONS, BATTERY, AUTOSTART, TILE), items(sdk = 37))
    }

    @Test
    fun whatIsGrantedIsNotListed() {
        assertEquals(listOf(NOTIFICATIONS, BATTERY, AUTOSTART, TILE), items(localNetwork = true))
        assertEquals(listOf(LOCAL_NETWORK, BATTERY, AUTOSTART, TILE), items(notifications = true))
        assertEquals(listOf(LOCAL_NETWORK, NOTIFICATIONS, AUTOSTART, TILE), items(exempt = true))
        assertEquals(
            listOf(TILE),
            items(localNetwork = true, notifications = true, exempt = true, manufacturer = "Google"),
        )
    }

    @Test
    fun whatCannotBeCheckedOrDoneWithoutCanBeDismissed() {
        assertEquals(listOf(LOCAL_NETWORK, NOTIFICATIONS, AUTOSTART, TILE), items(dismissed = setOf(BATTERY)))
        assertEquals(listOf(LOCAL_NETWORK, NOTIFICATIONS, BATTERY, TILE), items(dismissed = setOf(AUTOSTART)))
        assertEquals(listOf(LOCAL_NETWORK, NOTIFICATIONS, BATTERY, AUTOSTART), items(dismissed = setOf(TILE)))
        assertEquals(listOf(LOCAL_NETWORK, NOTIFICATIONS), items(dismissed = SetupItem.entries.toSet()))
    }

    @Test
    fun autostartOnlyOnXiaomi() {
        for (name in listOf("Xiaomi", "xiaomi", "XIAOMI")) {
            assertEquals(listOf(AUTOSTART), items(30, exempt = true, manufacturer = name))
        }
        for (name in listOf("Google", "samsung", "")) {
            assertEquals(emptyList<SetupItem>(), items(30, exempt = true, manufacturer = name))
        }
    }
}

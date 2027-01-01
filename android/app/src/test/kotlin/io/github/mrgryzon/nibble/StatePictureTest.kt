// SPDX-License-Identifier: GPL-3.0-or-later
package io.github.mrgryzon.nibble

import org.junit.Assert.assertEquals
import org.junit.Test

class StatePictureTest {
    @Test
    fun thePictureFollowsTheState() {
        val expected = mapOf(
            SyncState.Stopped to Picture.OFF,
            SyncState.Starting to Picture.WAITING,
            SyncState.NoWifi to Picture.WAITING,
            SyncState.Running(connected = 0) to Picture.WAITING,
            SyncState.Running(connected = 2) to Picture.LINKED,
            SyncState.Running(connected = 1, blocked = true) to Picture.ATTENTION,
            SyncState.Silent(Silence.WAITING) to Picture.WAITING,
            SyncState.Silent(Silence.NOT_CHOSEN) to Picture.WAITING,
            SyncState.Silent(Silence.WAITING, blocked = true) to Picture.ATTENTION,
            SyncState.Failed(Failure.NETWORK) to Picture.ATTENTION,
        )
        assertEquals(expected, expected.keys.associateWith(::picture))
    }
}

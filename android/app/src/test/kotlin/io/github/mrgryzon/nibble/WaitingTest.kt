// SPDX-License-Identifier: GPL-3.0-or-later
package io.github.mrgryzon.nibble

import io.github.mrgryzon.nibble.core.ffi.DeviceKind
import io.github.mrgryzon.nibble.core.ffi.FileAccess
import io.github.mrgryzon.nibble.core.ffi.ImageFormat
import io.github.mrgryzon.nibble.core.ffi.ItemId
import io.github.mrgryzon.nibble.core.ffi.PeerGrants
import io.github.mrgryzon.nibble.core.ffi.PeerInfo
import io.github.mrgryzon.nibble.core.ffi.PeerState
import io.github.mrgryzon.nibble.core.ffi.ReceiveMode
import io.github.mrgryzon.nibble.core.ffi.SendMode
import io.github.mrgryzon.nibble.core.ffi.WaitingClip
import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertNull
import org.junit.Assert.assertTrue
import org.junit.Test

class WaitingTest {
    private fun clip(text: String?, sensitive: Boolean = false, image: ImageFormat? = null) =
        WaitingClip(ItemId("a", 1u), "a", 0u, sensitive, text, image, 0u)

    private fun peer(send: SendMode, state: PeerState = PeerState.CONNECTED) = PeerInfo(
        id = "id",
        name = "PC",
        kind = DeviceKind.DESKTOP,
        fingerprint = "",
        fingerprintShort = "",
        state = state,
        lastSeenUnix = null,
        pairedAtUnix = 0u,
        files = FileAccess.SAVE,
        browse = false,
        mayBrowse = null,
        grants = PeerGrants(send, ReceiveMode.AUTO, sendSensitive = false, receiveSensitive = false),
    )

    @Test
    fun aSnippetIsOneLineWithNothingHidden() {
        assertEquals("a b c d", snippet("  a\r\n\nb\t c\u2028d  \n"))
        // A direction override, a zero width space, a control character.
        assertEquals("txt.exe", snippet("\u202Etxt\u200B.\u0007exe\u2069"))
        assertEquals("", snippet(" \n\u200F "))
    }

    @Test
    fun aSnippetIsCutByCharacters() {
        assertEquals("abc", snippet("abc", max = 3))
        assertEquals("abc…", snippet("abcd", max = 3))
        assertEquals("abc…", snippet("abc d", max = 3))
        assertEquals("👍👍…", snippet("👍👍👍", max = 2))
        assertEquals("x", snippet(" ".repeat(10_000) + "x", max = 3))
        assertEquals(SNIPPET_CHARS + 1, snippet("y".repeat(1 shl 20)).length)
    }

    @Test
    fun aCardKeepsLinesButNothingHidden() {
        assertEquals("a\n\tb\nc", cardText("a\r\n\tb\u2029\u202Ec"))
        assertEquals("ab…", cardText("abc", max = 2))
    }

    @Test
    fun onlyAWholeWebAddressIsALink() {
        assertEquals("https://example.org/a?b=1#c", webLink(" https://example.org/a?b=1#c\n"))
        assertEquals("HTTP://192.0.2.1:8080/", webLink("HTTP://192.0.2.1:8080/"))
        for (other in listOf(
            "see https://example.org",
            "https://example.org and more",
            "https://example.org\nhttps://example.net",
            "https://exa\u202Emple.org",
            "file:///etc/passwd",
            "intent://x#Intent;end",
            "javascript:alert(1)",
            "nibble://pair?v=1",
            "https:",
            "https:///path",
            "https:\\\\example.org",
            "example.org",
            "",
            "https://example.org/" + "a".repeat(3_000),
        )) {
            assertNull(other.take(40), webLink(other))
        }
    }

    @Test
    fun aNotificationNeverShowsAPasswordAndNothingWithPreviewsOff() {
        assertEquals("a b", noticeText(clip("a\nb"), previews = true))
        assertNull(noticeText(clip("a"), previews = false))
        assertNull(noticeText(clip("secret", sensitive = true), previews = true))
        assertNull(noticeText(clip(null, image = ImageFormat.PNG), previews = true))
        assertNull(noticeText(clip("\n"), previews = true))
    }

    @Test
    fun onlyAutomaticDevicesGetWhatIsReadByItself() {
        assertTrue(sendsByItself(listOf(peer(SendMode.MANUAL), peer(SendMode.AUTO, PeerState.OFFLINE))))
        assertFalse(sendsByItself(listOf(peer(SendMode.MANUAL), peer(SendMode.NEVER))))
    }

    @Test
    fun theButtonNeedsAConnectedDeviceThatMayGetSomething() {
        assertTrue(canSend(listOf(peer(SendMode.MANUAL))))
        assertTrue(canSend(listOf(peer(SendMode.AUTO))))
        assertFalse(canSend(listOf(peer(SendMode.NEVER), peer(SendMode.AUTO, PeerState.OFFLINE))))
        assertFalse(canSend(emptyList()))
    }

    @Test
    fun whatIsReadByItselfIsMarkedSo() {
        val text = ClipContent.Text("x", sensitive = true).asAuto() as ClipContent.Text
        assertTrue(text.auto && text.sensitive)
        assertEquals("x", text.text)
        assertNull(null.asAuto())
        assertEquals(ClipContent.Unreadable, ClipContent.Unreadable.asAuto())
    }
}

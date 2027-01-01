// SPDX-License-Identifier: GPL-3.0-or-later
package io.github.mrgryzon.nibble

import io.github.mrgryzon.nibble.core.ffi.DeviceKind
import io.github.mrgryzon.nibble.core.ffi.PairFailure
import io.github.mrgryzon.nibble.core.ffi.PairingDevice
import io.github.mrgryzon.nibble.core.ffi.PairedInfo
import io.github.mrgryzon.nibble.core.ffi.PairingUpdate
import io.github.mrgryzon.nibble.core.ffi.RejectReason
import io.github.mrgryzon.nibble.core.ffi.ResponderFailure
import io.github.mrgryzon.nibble.core.ffi.WindowEnd
import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertNull
import org.junit.Assert.assertSame
import org.junit.Assert.assertTrue
import org.junit.Test

private val INFO = PairedInfo("id", "PC", DeviceKind.DESKTOP, "aaaa", "bbbb", true)
private const val LINK = "nibble://pair?s=topsecret"

private fun PairingState.then(vararg updates: PairingUpdate) =
    updates.fold(this) { state, update -> state.after(update, now = 1000) }

private fun window() = PairingState.Opening().then(PairingUpdate.WindowOpened(LINK, 120u)) as
    PairingState.Window

class PairingTest {
    @Test
    fun aWindowOpensAndSomeoneUsesIt() {
        val window = window()
        assertEquals(LINK, window.link)
        assertEquals(121_000, window.expiresAt)
        assertFalse(window.toString(), window.toString().contains("secret"))
        val renewed = window.then(PairingUpdate.NewUri("new")) as PairingState.Window
        assertEquals("new" to window.expiresAt, renewed.link to renewed.expiresAt)
        assertSame(window, window.then(PairingUpdate.Rejected(RejectReason.AUTH_FAILED)))

        val checking = window.then(PairingUpdate.PeerAuthenticated("id"))
        assertEquals(PairingState.Checking(null), checking)
        val done = PairingState.Success(INFO)
        assertEquals(done, checking.then(PairingUpdate.Paired(INFO)))
        assertEquals(done, window.then(PairingUpdate.Paired(INFO)))
        assertEquals(done, done.then(PairingUpdate.WindowClosed(WindowEnd.PAIRED)))
    }

    @Test
    fun aFailedAttemptStaysFailed() {
        val failed = PairingState.Checking(null).then(
            PairingUpdate.Failed(ResponderFailure.CONNECTION_LOST),
        )
        assertEquals(
            PairingState.Failed(PairingError.Code(ResponderFailure.CONNECTION_LOST)),
            failed,
        )
        assertEquals(failed, failed.then(PairingUpdate.WindowClosed(WindowEnd.INCOMPLETE)))
        assertEquals(
            PairingState.Failed(PairingError.Unavailable),
            PairingState.Opening().then(PairingUpdate.WindowFailed("no network", null)),
        )
    }

    @Test
    fun aWindowEnds() {
        for (end in listOf(WindowEnd.EXPIRED, WindowEnd.INCOMPLETE, WindowEnd.FAILURES)) {
            assertEquals(PairingState.WindowEnded(end), window().then(PairingUpdate.WindowClosed(end)))
        }
        // Ours to decide, so these are about an older window.
        for (end in listOf(WindowEnd.PAIRED, WindowEnd.CANCELLED, WindowEnd.REPLACED)) {
            val window = window()
            assertSame(window, window.then(PairingUpdate.WindowClosed(end)))
        }
        val opening = PairingState.Opening()
        assertSame(opening, opening.then(PairingUpdate.WindowClosed(WindowEnd.EXPIRED)))
        assertSame(opening, opening.then(PairingUpdate.Failed(ResponderFailure.CANCELLED)))
        assertSame(opening, opening.then(PairingUpdate.Paired(INFO)))
    }

    @Test
    fun usingALink() {
        val connecting = PairingState.Connecting(2u)
        val checking = connecting.then(PairingUpdate.InitiatorConnected(2u, "id"))
        assertEquals(PairingState.Checking(2u), checking)
        assertEquals(checking, checking.then(PairingUpdate.InitiatorAuthenticated(2u, "id")))
        assertEquals(
            PairingState.Success(INFO),
            checking.then(PairingUpdate.InitiatorSucceeded(2u, INFO)),
        )
        val failed = connecting.then(
            PairingUpdate.InitiatorFailed(2u, PairFailure.Rejected(RejectReason.AUTH_FAILED), true),
        )
        assertEquals(
            PairingState.Failed(
                PairingError.Link(PairFailure.Rejected(RejectReason.AUTH_FAILED)),
                freshCode = true,
            ),
            failed,
        )
    }

    @Test
    fun updatesOfAnotherAttemptAreIgnored() {
        val others = arrayOf(
            PairingUpdate.InitiatorConnected(1u, "id"),
            PairingUpdate.InitiatorAuthenticated(1u, "id"),
            PairingUpdate.InitiatorSucceeded(1u, INFO),
            PairingUpdate.InitiatorFailed(1u, PairFailure.Cancelled, false),
            PairingUpdate.WindowClosed(WindowEnd.EXPIRED),
            PairingUpdate.PeerAuthenticated("id"),
            PairingUpdate.Failed(ResponderFailure.CANCELLED),
            PairingUpdate.Paired(INFO),
            PairingUpdate.WindowOpened(LINK, 120u),
        )
        for (state in listOf(PairingState.Connecting(2u), PairingState.Checking(2u))) {
            assertEquals(state, state.then(*others))
        }
        for (state in listOf(PairingState.Idle, PairingState.Success(INFO))) {
            assertEquals(state, state.then(*others))
        }
    }

    private fun shownCode(renewed: Boolean = false) =
        PairingUpdate.Code("1234 5678", listOf("192.0.2.7:4000", "192.0.2.8:4000"), 120u, renewed)

    @Test
    fun aCodeWindow() {
        val opening = PairingState.Opening(digits = true)
        val window = opening.then(shownCode()) as PairingState.CodeWindow
        assertEquals("1234 5678", window.code)
        assertEquals("192.0.2.7:4000", window.address)
        assertEquals(121_000, window.expiresAt)
        assertFalse(window.renewed)
        assertFalse(window.toString(), "1234" in window.toString())
        assertTrue(window.active && window.showsCode && !window.isResult)
        assertTrue((window.then(shownCode(renewed = true)) as PairingState.CodeWindow).renewed)
        assertEquals(
            PairingState.Checking(null),
            window.then(PairingUpdate.PeerAuthenticated("id")),
        )
        assertEquals(PairingState.Success(INFO), window.then(PairingUpdate.Paired(INFO)))
        assertEquals(
            PairingState.WindowEnded(WindowEnd.EXPIRED),
            window.then(PairingUpdate.WindowClosed(WindowEnd.EXPIRED)),
        )
    }

    @Test
    fun switchingTheKindOfWindowIsNoFailure() {
        val digits = PairingState.Opening(digits = true)
        val link = PairingState.Opening()
        val replaced = PairingUpdate.WindowClosed(WindowEnd.REPLACED)
        // Late words of the window that was replaced.
        assertSame(digits, digits.then(replaced, PairingUpdate.WindowOpened(LINK, 120u)))
        assertSame(link, link.then(replaced, shownCode()))
        assertSame(link, link.then(PairingUpdate.WindowFailed("locked", 30u)))
        val code = digits.then(shownCode())
        assertSame(code, code.then(replaced, PairingUpdate.WindowOpened(LINK, 120u)))
    }

    @Test
    fun theThirdWrongCodeLocks() {
        val window = PairingState.Opening(digits = true).then(shownCode())
        // Asked again, to hear how long.
        val asked = window.then(PairingUpdate.WindowClosed(WindowEnd.FAILURES))
        assertEquals(PairingState.Opening(digits = true), asked)
        val locked = asked.then(PairingUpdate.WindowFailed("too many wrong codes", 30u))
        assertEquals(PairingState.Locked(31_000), locked)
        assertFalse(locked.active || locked.showsCode || locked.isResult)
    }

    @Test
    fun aTypedCodeThatFailsStaysOnItsPage() {
        for (reason in listOf(PairFailure.WrongCode, PairFailure.CodeGone, PairFailure.CodeUnsupported)) {
            val failed = PairingState.Connecting(3u, typed = true).then(
                PairingUpdate.InitiatorConnected(3u, "id"),
                PairingUpdate.InitiatorFailed(3u, reason, false),
            )
            assertEquals(PairingState.Failed(PairingError.Typed(reason)), failed)
            assertEquals(PairingError.Typed(reason), failed.entryError)
            assertFalse(failed.isResult)
        }
        assertTrue(PairingState.Failed(PairingError.Busy).isResult)
        assertEquals(R.string.fail_wrong_code, errorText(PairingError.Typed(PairFailure.WrongCode)))
        assertEquals(R.string.fail_code_gone, errorText(PairingError.Typed(PairFailure.CodeGone)))
        assertEquals(
            R.string.fail_code_unsupported,
            errorText(PairingError.Typed(PairFailure.CodeUnsupported)),
        )
        assertEquals(
            R.string.fail_code_unreachable,
            errorText(PairingError.Typed(PairFailure.Unreachable)),
        )
        assertEquals(R.string.fail_own_device, errorText(PairingError.Typed(PairFailure.OwnLink)))
        assertEquals(R.string.fail_timeout, errorText(PairingError.Typed(PairFailure.Timeout)))
    }

    @Test
    fun theCodeField() {
        assertEquals("", codeInput(""))
        assertEquals("12345678", codeInput("12345678"))
        assertEquals("12345678", codeInput("1234 5678"))
        assertEquals("12345678", codeInput(" 1234-5678\n"))
        assertEquals("12345678", codeInput("1234\u20135678"))
        for (bad in listOf("123456789", "1234a", "12.34", "\u0661", "+1")) assertNull(bad, codeInput(bad))
        assertFalse(codeComplete("1234567"))
        assertTrue(codeComplete("12345678"))
        assertEquals("1234", grouped("1234"))
        assertEquals("1234 5", grouped("12345"))
        assertEquals("1234 5678", grouped("12345678"))
        assertEquals("1 2 3 4, 5 6 7 8", spelled("1234 5678"))
    }

    @Test
    fun typedAddresses() {
        for (good in listOf("192.0.2.7:4000", "[2001:db8::1]:1", " 10.0.0.1:65535 ")) {
            assertEquals(good.trim(), typedAddress(good))
        }
        for (bad in listOf("", "192.0.2.7", "192.0.2.7:0", "192.0.2.7:65536", "host:1", "::1:5")) {
            assertNull(bad, typedAddress(bad))
        }
    }

    @Test
    fun oneAttemptDialsOneEntry() {
        fun device(instance: String, vararg addresses: String) =
            PairingDevice(instance, "Same name", DeviceKind.LAPTOP, addresses.toList())
        val devices = listOf(
            device("a", "192.0.2.1:1", "192.0.2.2:1"),
            device("b", "192.0.2.3:1"),
        )
        assertEquals(devices[0].addresses, addressesOf("a", "192.0.2.9:1", devices))
        assertEquals(devices[1].addresses, addressesOf("b", "", devices))
        assertEquals(listOf("192.0.2.9:1"), addressesOf(BY_ADDRESS, "192.0.2.9:1", devices))
        assertNull(addressesOf("gone", "", devices))
        assertNull(addressesOf("", "", devices))
        assertNull(addressesOf(BY_ADDRESS, "nonsense", devices))
    }

    @Test
    fun onlyPairingLinksFromTheCamera() {
        for (code in listOf(LINK, "NIBBLE://PAIR?x")) assertEquals(code, pairingLink(code))
        for (code in listOf("", "https://example.org", " $LINK", "nibble://other")) {
            assertNull(pairingLink(code))
        }
        val longest = "nibble://pair" + "x".repeat(512 - 13)
        assertEquals(longest, pairingLink(longest))
        assertNull(pairingLink(longest + "x"))
        // Counted in bytes.
        assertNull(pairingLink("nibble://pair" + "é".repeat(250)))
    }

    @Test
    fun namesAreCleaned() {
        assertEquals("ab[31mcde", cleanName("ab\u001b[31mc\n\u202Ed\u200Be\t"))
        assertEquals("Pixel \uD83D\uDCF1", cleanName("Pixel \uD83D\uDCF1"))
        assertEquals("ab", cleanName("a\u2028\u2066b\uFEFF\u061C"))
        assertEquals("\uD83D\uDCF1".repeat(64), cleanName("\uD83D\uDCF1".repeat(100)))
        assertEquals("kind", deviceName(" \u200B\n ", DeviceKind.PHONE) { "kind" })
        assertEquals("PC", deviceName("PC", DeviceKind.DESKTOP) { "kind" })
    }

    @Test
    fun whatMustBeCancelled() {
        assertTrue(window().active && window().showsCode && !window().isResult)
        assertTrue(PairingState.Checking(null).showsCode)
        assertFalse(PairingState.Checking(1u).showsCode)
        assertTrue(PairingState.Connecting(1u).active && !PairingState.Connecting(1u).showsCode)
        assertFalse(PairingState.Success(INFO).active)
    }
}

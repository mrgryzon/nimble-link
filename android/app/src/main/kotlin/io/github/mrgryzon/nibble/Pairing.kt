// SPDX-License-Identifier: GPL-3.0-or-later
package io.github.mrgryzon.nibble

import io.github.mrgryzon.nibble.core.ffi.DeviceKind
import io.github.mrgryzon.nibble.core.ffi.PairFailure
import io.github.mrgryzon.nibble.core.ffi.PairingDevice
import io.github.mrgryzon.nibble.core.ffi.PairedInfo
import io.github.mrgryzon.nibble.core.ffi.PairingUpdate
import io.github.mrgryzon.nibble.core.ffi.ResponderFailure
import io.github.mrgryzon.nibble.core.ffi.WindowEnd

/** The one pairing attempt that the UI follows. */
internal sealed interface PairingState {
    data object Idle : PairingState

    /** We asked for a window with a link, or with [digits]; it is not there yet. */
    data class Opening(val digits: Boolean = false) : PairingState

    /** Not a data class: [link] is a secret and must not end up in a log. */
    class Window(val link: String, val expiresAt: Long) : PairingState {
        override fun toString() = "Window(<redacted>)"
    }

    /** Our window with an 8-digit [code]. Not a data class, like [Window]: the code is a secret. */
    class CodeWindow(
        val code: String,
        val address: String?,
        val expiresAt: Long,
        /** Someone entered a wrong one. */
        val renewed: Boolean,
    ) : PairingState {
        override fun toString() = "CodeWindow(<redacted>)"
    }

    /** Too many wrong codes: none can be shown before [until]. */
    data class Locked(val until: Long) : PairingState

    /** [handle] of our attempt with another device's link, or with a [typed] code. */
    data class Connecting(val handle: ULong, val typed: Boolean = false) : PairingState

    /** [handle] is null when the other device uses our code. */
    data class Checking(val handle: ULong?, val typed: Boolean = false) : PairingState

    data class Success(val info: PairedInfo) : PairingState

    data class Failed(val error: PairingError, val freshCode: Boolean = false) : PairingState

    /** Our window closed before a device paired. */
    data class WindowEnded(val reason: WindowEnd) : PairingState
}

internal sealed interface PairingError {
    /** We used a link. */
    data class Link(val reason: PairFailure) : PairingError

    /** We showed the code. */
    data class Code(val reason: ResponderFailure) : PairingError

    /** We typed an 8-digit code. */
    data class Typed(val reason: PairFailure) : PairingError

    /** What was typed is not an address. */
    data object Address : PairingError

    /** An attempt that was just cancelled has not ended yet. */
    data object Busy : PairingError

    /** Sync stopped. */
    data object Stopped : PairingError

    data object Unavailable : PairingError
}

/** Waiting for something: leaving must cancel it in the core. */
internal val PairingState.active: Boolean
    get() = this is PairingState.Opening || this is PairingState.Window ||
        this is PairingState.CodeWindow || this is PairingState.Connecting ||
        this is PairingState.Checking

/** Our own window is open or about to be. */
internal val PairingState.showsCode: Boolean
    get() = this is PairingState.Opening || this is PairingState.Window ||
        this is PairingState.CodeWindow || (this is PairingState.Checking && handle == null)

/** A typed code that did not pair: said on the page where it is typed. */
internal val PairingState.entryError: PairingError?
    get() = (this as? PairingState.Failed)?.error
        ?.takeIf { it is PairingError.Typed || it is PairingError.Address }

/** Progress or a result, which the result screen shows. */
internal val PairingState.isResult: Boolean
    get() = this is PairingState.Connecting || this is PairingState.Checking ||
        this is PairingState.Success || (this is PairingState.Failed && entryError == null)

/** What [update] makes of this state. Updates that do not belong to it change nothing. */
internal fun PairingState.after(update: PairingUpdate, now: Long): PairingState {
    fun ours(handle: ULong) = (this is PairingState.Connecting && this.handle == handle) ||
        (this is PairingState.Checking && this.handle == handle)
    val typed = (this is PairingState.Connecting && typed) ||
        (this is PairingState.Checking && typed)
    val window = this is PairingState.Window || this is PairingState.CodeWindow
    val responding = window || (this is PairingState.Checking && handle == null)
    // What another kind of window says is about one that was replaced meanwhile.
    val opening = this as? PairingState.Opening
    return when (update) {
        is PairingUpdate.WindowOpened ->
            if (opening?.digits == false || this is PairingState.Window) {
                PairingState.Window(update.uri, now + update.expiresInSecs.toLong() * 1000)
            } else {
                this
            }
        is PairingUpdate.NewUri ->
            if (this is PairingState.Window) PairingState.Window(update.uri, expiresAt) else this
        is PairingUpdate.Code -> if (opening?.digits == true || this is PairingState.CodeWindow) {
            PairingState.CodeWindow(
                update.code,
                update.addresses.firstOrNull(),
                now + update.expiresInSecs.toLong() * 1000,
                update.renewed,
            )
        } else {
            this
        }
        is PairingUpdate.WindowFailed -> {
            val wait = update.retryInSecs
            when {
                opening == null -> this
                wait == null -> PairingState.Failed(PairingError.Unavailable)
                opening.digits -> PairingState.Locked(now + wait.toLong() * 1000)
                // A link is never locked out.
                else -> this
            }
        }
        is PairingUpdate.WindowClosed -> when (update.reason) {
            // Paired comes on its own. We cancel and replace windows ourselves and set the
            // state then, so these two can only be about an older window.
            WindowEnd.PAIRED, WindowEnd.CANCELLED, WindowEnd.REPLACED -> this
            // The third wrong code. Asking again tells how long to wait.
            WindowEnd.FAILURES -> when {
                this is PairingState.CodeWindow -> PairingState.Opening(digits = true)
                responding -> PairingState.WindowEnded(update.reason)
                else -> this
            }
            WindowEnd.EXPIRED, WindowEnd.INCOMPLETE ->
                if (responding) PairingState.WindowEnded(update.reason) else this
        }
        is PairingUpdate.Rejected -> this
        is PairingUpdate.PeerAuthenticated -> if (window) PairingState.Checking(null) else this
        is PairingUpdate.Paired -> if (responding) PairingState.Success(update.info) else this
        is PairingUpdate.Failed ->
            if (responding) PairingState.Failed(PairingError.Code(update.reason)) else this
        // The list of found devices, which NibbleNode keeps.
        is PairingUpdate.DeviceFound, is PairingUpdate.DeviceLost -> this
        is PairingUpdate.InitiatorConnected ->
            if (ours(update.handle)) PairingState.Checking(update.handle, typed) else this
        is PairingUpdate.InitiatorAuthenticated ->
            if (ours(update.handle)) PairingState.Checking(update.handle, typed) else this
        is PairingUpdate.InitiatorSucceeded ->
            if (ours(update.handle)) PairingState.Success(update.info) else this
        is PairingUpdate.InitiatorFailed -> when {
            !ours(update.handle) -> this
            typed -> PairingState.Failed(PairingError.Typed(update.reason))
            else -> PairingState.Failed(PairingError.Link(update.reason), update.suggestFreshCode)
        }
    }
}

private const val LINK_PREFIX = "nibble://pair"
private const val MAX_LINK_BYTES = 512

/** [code] if a scan of it may start pairing. All real checks are the core's. */
internal fun pairingLink(code: String): String? = code.takeIf {
    it.startsWith(LINK_PREFIX, ignoreCase = true) && it.toByteArray().size <= MAX_LINK_BYTES
}

private const val MAX_NAME_CHARS = 64

// As in nibble-cli's render.rs, and the line and paragraph separators.
internal fun hidden(c: Int) = Character.isISOControl(c) || c == 0x061C || c in 0x200B..0x200F ||
    c in 0x2028..0x202E || c in 0x2060..0x2064 || c in 0x2066..0x2069 || c == 0xFEFF

/** Text from the core or another device, safe to show: nothing hidden and at most [max] long. */
internal fun cleanText(text: String, max: Int): String {
    val out = StringBuilder()
    text.codePoints().filter { !hidden(it) }.limit(max.toLong())
        .forEach { out.appendCodePoint(it) }
    return out.toString().trim()
}

/** A name from another device. Empty when nothing visible is left. */
internal fun cleanName(name: String): String = cleanText(name, MAX_NAME_CHARS)

internal fun deviceName(name: String, kind: DeviceKind, kindName: (DeviceKind) -> String): String =
    cleanName(name).ifEmpty { kindName(kind) }

private const val CODE_DIGITS = 8
private val DASHES = '\u2010'..'\u2015'

/** The code field's digits after [text] was typed or pasted into it, or null to refuse that. */
internal fun codeInput(text: String): String? = text
    .filterNot { it.isWhitespace() || it == '-' || it in DASHES }
    .takeIf { digits -> digits.length <= CODE_DIGITS && digits.all { it in '0'..'9' } }

internal fun codeComplete(digits: String) = digits.length == CODE_DIGITS

/** `1234 5678`, also while only part of it is there. */
internal fun grouped(digits: String) =
    if (digits.length <= CODE_DIGITS / 2) digits
    else digits.take(CODE_DIGITS / 2) + " " + digits.drop(CODE_DIGITS / 2)

/** For TalkBack, digit by digit: `1 2 3 4, 5 6 7 8`. */
internal fun spelled(code: String) =
    code.split(' ').joinToString { group -> group.toList().joinToString(" ") }

private val ADDRESS = Regex("""(\d{1,3}(\.\d{1,3}){3}|\[[0-9a-fA-F:.]+]):(\d{1,5})""")

/** [text] as `ip:port` or `[v6]:port`, or null. The core has the last word. */
internal fun typedAddress(text: String): String? = text.trim().takeIf { address ->
    ADDRESS.matchEntire(address)?.let { it.groupValues[3].toInt() in 1..65535 } == true
}

/** The choice of the last row, where the address is typed; no instance name is like it. */
internal const val BY_ADDRESS = "address"

/**
 * Where to dial for the chosen row, or null: no such entry (any more), or no address yet. The
 * addresses of two entries are never mixed.
 */
internal fun addressesOf(
    chosen: String,
    typed: String,
    devices: List<PairingDevice>,
): List<String>? = if (chosen == BY_ADDRESS) {
    typedAddress(typed)?.let(::listOf)
} else {
    devices.find { it.instance == chosen }?.addresses?.takeIf { it.isNotEmpty() }
}

// SPDX-License-Identifier: GPL-3.0-or-later
package io.github.mrgryzon.nibble

import io.github.mrgryzon.nibble.core.ffi.PeerInfo
import io.github.mrgryzon.nibble.core.ffi.PeerState
import io.github.mrgryzon.nibble.core.ffi.ReceiveMode
import io.github.mrgryzon.nibble.core.ffi.SendMode
import io.github.mrgryzon.nibble.core.ffi.WaitingClip
import java.net.URI
import java.net.URISyntaxException
import java.util.Locale

/*
 * Sending by hand and copies that wait: the parts without Android, so that the JVM can test them.
 * Text from another device is untrusted and private: nothing here keeps or logs it.
 */

/** The start of a text, in a notification. */
internal const val SNIPPET_CHARS = 100

/** As much of a text as a card draws. "Copy" gives all of it. */
internal const val CARD_CHARS = 10_000

private const val MAX_LINK_CHARS = 2_000
private const val ELLIPSIS = '…'

private fun isLineBreak(c: Int) = c == '\n'.code || c == '\r'.code || c == 0x85 || c == 0x2028 || c == 0x2029

/** One line: white space and line breaks become single spaces, hidden characters go. */
internal fun snippet(text: String, max: Int = SNIPPET_CHARS): String {
    val out = StringBuilder()
    var count = 0
    var space = false
    val points = text.codePoints().iterator()
    while (points.hasNext()) {
        val c = points.nextInt()
        when {
            Character.isWhitespace(c) || isLineBreak(c) -> space = count > 0
            hidden(c) -> Unit
            else -> {
                if (count + (if (space) 1 else 0) >= max) return out.append(ELLIPSIS).toString()
                if (space) {
                    out.append(' ')
                    count++
                    space = false
                }
                out.appendCodePoint(c)
                count++
            }
        }
    }
    return out.toString()
}

/** As [snippet], but lines and tabs stay. */
internal fun cardText(text: String, max: Int = CARD_CHARS): String {
    val out = StringBuilder()
    var count = 0
    val points = text.replace("\r\n", "\n").codePoints().iterator()
    while (points.hasNext()) {
        var c = points.nextInt()
        if (isLineBreak(c)) c = '\n'.code
        if (c != '\n'.code && c != '\t'.code && hidden(c)) continue
        if (count == max) return out.append(ELLIPSIS).toString()
        out.appendCodePoint(c)
        count++
    }
    return out.toString()
}

/** [text] if all of it is one http or https address, for "Open link". */
internal fun webLink(text: String): String? {
    val link = text.trim()
    val odd = link.length > MAX_LINK_CHARS ||
        link.codePoints().anyMatch { hidden(it) || Character.isWhitespace(it) || Character.isSpaceChar(it) }
    if (odd) return null
    val uri = try {
        URI(link)
    } catch (_: URISyntaxException) {
        return null // Its message would hold the text.
    }
    val scheme = uri.scheme?.lowercase(Locale.ROOT)
    return link.takeIf { (scheme == "http" || scheme == "https") && !uri.rawAuthority.isNullOrEmpty() }
}

/** The start of the text, if a notification may show it: never a password. */
internal fun noticeText(clip: WaitingClip, previews: Boolean): String? {
    if (!previews || clip.sensitive) return null
    return clip.text?.let { snippet(it) }?.ifEmpty { null }
}

/** Whether what is read without a tap has a device to go to: by-hand ones do not get it. */
internal fun sendsByItself(peers: List<PeerInfo>) = peers.any { it.grants.send == SendMode.AUTO }

/** Whether "Send clipboard" has a device that can get it now. */
internal fun canSend(peers: List<PeerInfo>) =
    peers.any { it.state == PeerState.CONNECTED && it.grants.send != SendMode.NEVER }

/** What is read by itself, not on a tap: devices set to "by hand" do not get it. */
internal fun ClipContent?.asAuto(done: (() -> Unit)? = null): ClipContent? = when (this) {
    is ClipContent.Text -> ClipContent.Text(text, sensitive, auto = true)
    is ClipContent.Image -> ClipContent.Image(uri, sensitive, auto = true, done ?: this.done)
    else -> this
}

internal val PeerInfo.sendsByHand get() = grants.send == SendMode.MANUAL

internal val PeerInfo.asks get() = grants.receive == ReceiveMode.ASK

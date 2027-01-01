// SPDX-License-Identifier: GPL-3.0-or-later
package io.github.mrgryzon.nibble

import android.content.ClipDescription
import android.content.ClipboardManager
import android.content.Context
import android.net.Uri
import io.github.mrgryzon.nibble.core.ffi.SkipReason
import kotlin.math.abs

/** An older clip is not sent when the app is opened: it must not replace what a PC has now. */
private const val FRESH_MS = 2 * 60_000L

// The constant is API 33, the key is older.
private const val EXTRA_SENSITIVE = "android.content.extra.IS_SENSITIVE"

/** Marks a clip as written by us; its value says which item it is. */
internal fun markerKey(context: Context) = context.packageName + ".item"

/** What there is to send, or why not. No `toString`: it must never show the text. */
internal sealed interface ClipContent {
    /** [auto]: read by automatic sending, not on a tap. */
    class Text(val text: String, val sensitive: Boolean = false, val auto: Boolean = false) : ClipContent

    /**
     * Another app's picture, not read yet. [done] is called once the URI is not needed any more:
     * the window that was given the right to read it may then go.
     */
    class Image(
        val uri: Uri,
        val sensitive: Boolean = false,
        val auto: Boolean = false,
        val done: () -> Unit = {},
    ) : ClipContent

    /** A picture that may not or cannot be read. */
    data object Unreadable : ClipContent

    data class Skip(val reason: SkipReason) : ClipContent
}

private fun List<String>.offer(kind: String) = any { it.startsWith("$kind/") }

/** What a clip's description says, so that the content is only read if it may be sent. */
internal data class ClipFacts(
    val mimeTypes: List<String>,
    val ownMarker: Boolean,
    val sensitive: Boolean,
    val excluded: Boolean,
)

internal fun skipReason(facts: ClipFacts, sensitiveAllowed: Boolean): SkipReason? = when {
    !facts.mimeTypes.offer("text") && !facts.mimeTypes.offer("image") -> SkipReason.Empty
    facts.ownMarker -> SkipReason.OwnWrite
    facts.excluded -> SkipReason.Excluded
    facts.sensitive && !sensitiveAllowed -> SkipReason.Sensitive
    else -> null
}

/** Whether a clip set at [timestamp] is to be sent when the app is opened. */
internal fun isNewClip(timestamp: Long, handled: Long, now: Long) =
    timestamp != handled && abs(now - timestamp) <= FRESH_MS

/** Public API from Android 37.2, which compileSdk does not have yet. If it fails: excluded. */
private fun excludedFromRemote(description: ClipDescription): Boolean = try {
    val method = ClipDescription::class.java.getMethod("isExcludedFromRemoteClipboard")
    method.invoke(description) != false
} catch (_: NoSuchMethodException) {
    false
} catch (_: ReflectiveOperationException) {
    true
} catch (_: RuntimeException) {
    true
}

/** Reads the clipboard, which needs a window of ours with the focus. Main thread only. */
internal object ClipboardReader {
    /** The timestamp of the last clip that was looked at, to be sent or not. */
    private var handled = 0L

    fun read(context: Context, sensitiveAllowed: Boolean): ClipContent {
        val clipboard = context.getSystemService(ClipboardManager::class.java)
        val description = clipboard.primaryClipDescription
            ?: return ClipContent.Skip(SkipReason.Empty)
        handled = description.timestamp
        skipReason(facts(context, description), sensitiveAllowed)
            ?.let { return ClipContent.Skip(it) }
        val clip = try {
            clipboard.primaryClip
        } catch (_: RuntimeException) {
            null // For example too large for Binder.
        } ?: return ClipContent.Skip(SkipReason.Empty)
        // Another app may have copied something since: decide again from what was read (SR3-01).
        val facts = facts(context, clip.description)
        skipReason(facts, sensitiveAllowed)?.let { return ClipContent.Skip(it) }
        handled = clip.description.timestamp
        // Text wins, as on Linux. Only the text itself: no intent is turned into text.
        val item = clip.getItemAt(0)
        val text = if (facts.mimeTypes.offer("text")) item?.text?.toString() else null
        if (!text.isNullOrEmpty()) return ClipContent.Text(text, facts.sensitive)
        val uri = item?.uri
        if (clip.itemCount != 1 || uri == null || !facts.mimeTypes.offer("image")) {
            return ClipContent.Skip(SkipReason.Empty)
        }
        if (!mayRead(context, uri)) return ClipContent.Unreadable
        return ClipContent.Image(uri, facts.sensitive)
    }

    private fun facts(context: Context, description: ClipDescription) = ClipFacts(
        List(description.mimeTypeCount, description::getMimeType),
        description.extras?.containsKey(markerKey(context)) == true,
        description.extras?.getBoolean(EXTRA_SENSITIVE) == true,
        excludedFromRemote(description),
    )

    /** [read], or null if the clip is old or was looked at before. */
    fun readIfNew(context: Context, sensitiveAllowed: Boolean): ClipContent? {
        val description = context.getSystemService(ClipboardManager::class.java)
            .primaryClipDescription ?: return null
        if (!isNewClip(description.timestamp, handled, System.currentTimeMillis())) return null
        return read(context, sensitiveAllowed)
    }
}

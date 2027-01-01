// SPDX-License-Identifier: GPL-3.0-or-later
package io.github.mrgryzon.nibble

import io.github.mrgryzon.nibble.core.ffi.BrowseFailure
import io.github.mrgryzon.nibble.core.ffi.BrowseResult
import io.github.mrgryzon.nibble.core.ffi.CopyFile
import io.github.mrgryzon.nibble.core.ffi.ListingEntry
import io.github.mrgryzon.nibble.core.ffi.PeerState
import io.github.mrgryzon.nibble.core.ffi.ShareException

/*
 * What the pages about shared folders show, without Android, so that the JVM tests cover it.
 *
 * Names of another device are untrusted and private: they are shown through [shownName] only,
 * sent back as they came, and never logged or saved.
 */

/** Why a folder cannot be shared; the words of the core's `ShareError`. */
internal enum class ShareProblem {
    MISSING, ROOT, HOME, HIDDEN, PROTECTED, PATH, ALREADY, TOO_MANY, UNSUPPORTED, NOT_RUNNING;

    companion object {
        fun of(e: ShareException) = when (e) {
            is ShareException.Missing -> MISSING
            is ShareException.Root -> ROOT
            is ShareException.Home -> HOME
            is ShareException.Hidden -> HIDDEN
            is ShareException.Protected -> PROTECTED
            is ShareException.Path -> PATH
            is ShareException.Already -> ALREADY
            is ShareException.TooMany -> TOO_MANY
            is ShareException.Unsupported -> UNSUPPORTED
        }
    }
}

/** "Browse files" on a device's page. */
internal enum class BrowseRow { HIDDEN, OPEN, NOT_ALLOWED, NOT_CONNECTED }

/** [mayBrowse] null while connected: an older version, which knows nothing of this. */
internal fun browseRow(state: PeerState, mayBrowse: Boolean?): BrowseRow = when {
    state != PeerState.CONNECTED -> BrowseRow.NOT_CONNECTED
    mayBrowse == null -> BrowseRow.HIDDEN
    mayBrowse -> BrowseRow.OPEN
    else -> BrowseRow.NOT_ALLOWED
}

/** Why a folder is not shown. */
internal enum class Problem { NOT_SHARED, NOT_AVAILABLE, BUSY, LOST, INVALID }

/** What keeps a device's folders from being read now, if anything. */
internal fun blocked(state: PeerState, mayBrowse: Boolean?): Problem? =
    when (browseRow(state, mayBrowse)) {
        BrowseRow.OPEN -> null
        BrowseRow.NOT_CONNECTED -> Problem.LOST
        BrowseRow.NOT_ALLOWED, BrowseRow.HIDDEN -> Problem.NOT_SHARED
    }

internal sealed interface Shown {
    data object Loading : Shown

    data class Listed(val entries: List<ListingEntry>, val more: Boolean, val leftOut: UInt) : Shown

    data class Failed(val problem: Problem) : Shown
}

internal fun shown(result: BrowseResult): Shown = when (result) {
    is BrowseResult.Listed -> Shown.Listed(result.entries, result.more, result.leftOut)
    is BrowseResult.Failed -> Shown.Failed(
        when (result.reason) {
            BrowseFailure.NOT_SHARED -> Problem.NOT_SHARED
            BrowseFailure.NOT_AVAILABLE -> Problem.NOT_AVAILABLE
            BrowseFailure.BUSY -> Problem.BUSY
            BrowseFailure.UNREACHABLE -> Problem.LOST
            BrowseFailure.INVALID -> Problem.INVALID
        },
    )
}

/** One folder on the way down. [folder] 0: the list of shared folders. */
internal data class Level(
    val folder: UInt = 0u,
    val path: List<String> = emptyList(),
    /** The folder's name as listed; null at the top. */
    val name: String? = null,
    /** The request whose answer counts; 0: none yet. */
    val asked: Int = 0,
    val shown: Shown = Shown.Loading,
    /** Indices of the chosen files. */
    val chosen: Set<Int> = emptySet(),
) {
    val entries: List<ListingEntry> get() = (shown as? Shown.Listed)?.entries.orEmpty()

    /** There is a file to choose. */
    val hasFiles: Boolean get() = entries.any { !it.folder }

    /** Names and sizes of the chosen files, as listed. */
    fun chosenFiles(): List<CopyFile> =
        chosen.sorted().mapNotNull { entries.getOrNull(it) }.map { CopyFile(it.name, it.size) }

    /** Whether to ask again when it comes back into view, or the device does. */
    val stale: Boolean
        get() = shown == Shown.Loading ||
            shown == Shown.Failed(Problem.LOST) || shown == Shown.Failed(Problem.NOT_SHARED)
}

/** Where the user is in another device's folders. */
internal data class Browsing(
    val levels: List<Level> = listOf(Level()),
    /** Requests asked so far. */
    private val requests: Int = 0,
) {
    val top: Level get() = levels.last()
    val depth: Int get() = levels.size - 1

    private fun withTop(level: Level) = copy(levels = levels.dropLast(1) + level)

    /** A new request for the folder in view; answers to older ones count no more. */
    fun ask(): Browsing = copy(requests = requests + 1)
        .withTop(top.copy(asked = requests + 1, shown = Shown.Loading, chosen = emptySet()))

    /** The answer to request [asked]: dropped if its folder was left or is not waiting. */
    fun answer(asked: Int, answer: Shown): Browsing = copy(
        levels = levels.map {
            if (it.asked == asked && it.shown == Shown.Loading) it.copy(shown = answer) else it
        },
    )

    /** Into the folder at [index]; null if there is none. */
    fun open(index: Int): Browsing? {
        val entry = top.entries.getOrNull(index)?.takeIf { it.folder } ?: return null
        val below = if (top.folder == 0u) {
            Level(entry.id, emptyList(), entry.name)
        } else {
            Level(top.folder, top.path + entry.name, entry.name)
        }
        return copy(levels = levels + below)
    }

    /** One folder up; null at the top. */
    fun up(): Browsing? = if (depth == 0) null else copy(levels = levels.dropLast(1))

    /** Choose a file or leave it; null: it would be one too many. */
    fun toggle(index: Int): Browsing? {
        if (top.entries.getOrNull(index)?.folder != false) return this
        return when {
            index in top.chosen -> withTop(top.copy(chosen = top.chosen - index))
            top.chosen.size >= MAX_FILES -> null
            else -> withTop(top.copy(chosen = top.chosen + index))
        }
    }

    fun clearChosen(): Browsing = withTop(top.copy(chosen = emptySet()))

    /** Nothing can be read for now: what is shown goes, and what is on its way does not count. */
    fun block(problem: Problem): Browsing = copy(
        levels = levels.map { it.copy(shown = Shown.Failed(problem), chosen = emptySet()) },
    )
}

/** Names longer than this are cut before a text gets them; a narrow one cuts further. */
private const val NAME_CHARS = 200

/** A name as shown: one line, nothing that hides or turns text around, the extension kept. */
internal fun shownName(name: String, unnamed: String): String =
    shortName(cleanText(name, Int.MAX_VALUE), NAME_CHARS).ifEmpty { unnamed }

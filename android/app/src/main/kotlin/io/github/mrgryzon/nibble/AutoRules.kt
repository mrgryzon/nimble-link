// SPDX-License-Identifier: GPL-3.0-or-later
package io.github.mrgryzon.nibble

/*
 * Automatic sending (ADR 0006): the parts without Android, so that the JVM can test them.
 */

/**
 * What `ClipboardService` writes before the name of an app it refuses the clipboard. Data: a new
 * Android version may word it differently.
 */
private val DENIALS = listOf("Denying clipboard access to ")

/** The line is about us: our name, not a longer one that begins with it. */
internal fun isDenial(line: String, packageName: String): Boolean = DENIALS.any { wording ->
    val marker = "ClipboardService: $wording$packageName"
    val at = line.indexOf(marker)
    at >= 0 && line.getOrNull(at + marker.length).let { it == null || it == ',' || it == ' ' }
}

/** Far longer than a denial line. */
internal const val MAX_LINE_CHARS = 512

/** Cuts a stream into lines. A longer one than [MAX_LINE_CHARS] is dropped, not collected. */
internal class Lines(private val line: (String) -> Unit) {
    private val buffer = StringBuilder()
    private var tooLong = false

    fun add(chars: CharArray, count: Int) {
        for (i in 0 until count) {
            val char = chars[i]
            when {
                char == '\n' -> {
                    if (!tooLong) line(buffer.toString())
                    buffer.setLength(0)
                    tooLong = false
                }
                tooLong -> Unit
                buffer.length == MAX_LINE_CHARS -> tooLong = true
                else -> buffer.append(char)
            }
        }
    }
}

/** One copy makes 2 to 4 lines within a few milliseconds. */
internal const val DEBOUNCE_MS = 500L

/** Against an app that writes the clipboard all the time: so many reads in [LIMIT_WINDOW_MS]. */
internal const val LIMIT_READS = 10
internal const val LIMIT_WINDOW_MS = 60_000L

/** Whether a denial line at [accept]'s time is to be followed by a read. */
internal class ReadLimit {
    private val reads = ArrayDeque<Long>()

    fun accept(now: Long): Boolean {
        if (reads.isNotEmpty() && now - reads.last() < DEBOUNCE_MS) return false
        while (reads.isNotEmpty() && now - reads.first() >= LIMIT_WINDOW_MS) reads.removeFirst()
        if (reads.size >= LIMIT_READS) return false
        reads.addLast(now)
        return true
    }
}

/** The `logcat` that is being followed. */
internal enum class Child {
    NONE,

    /** Started, not yet known to see other apps' lines. */
    STARTING,
    READY,

    /** It does not see them: the user did not allow it, or the system did not ask. */
    BLIND,
}

/** What the page, the main screen and the notification say. */
internal enum class AutoState {
    OFF,
    SYNC_OFF,
    NO_PERMISSION,

    /** Never passed on this system version. */
    NEEDS_TEST,
    PAUSED,
    STARTING,
    BLIND,
    ACTIVE,
    ;

    /** Switched on, and opening the app is what helps. */
    val needsUser: Boolean get() = this == NO_PERMISSION || this == NEEDS_TEST || this == PAUSED || this == BLIND
}

internal data class AutoInputs(
    /** The user's switch. */
    val enabled: Boolean = false,
    /** The test passed with the system as it is now. */
    val tested: Boolean = false,
    /** A test is running, or its result is still on the screen. */
    val testing: Boolean = false,
    /** The sync service runs. */
    val syncOn: Boolean = false,
    val readLogs: Boolean = false,
    val overlay: Boolean = false,
)

internal fun autoState(inputs: AutoInputs, child: Child): AutoState = when {
    !inputs.enabled -> AutoState.OFF
    !inputs.syncOn -> AutoState.SYNC_OFF
    !inputs.readLogs || !inputs.overlay -> AutoState.NO_PERMISSION
    !inputs.tested -> AutoState.NEEDS_TEST
    child == Child.READY -> AutoState.ACTIVE
    child == Child.STARTING -> AutoState.STARTING
    child == Child.BLIND -> AutoState.BLIND
    else -> AutoState.PAUSED
}

/** Whether there should be a child at all. */
internal fun wantsChild(inputs: AutoInputs) = inputs.syncOn && inputs.readLogs && inputs.overlay &&
    (inputs.testing || inputs.enabled && inputs.tested)

/**
 * From Android 13 the system asks the user about each new reader of the log, and only while the
 * app is on the screen: one started from the background gets nothing, without any error.
 */
internal fun maySpawn(sdk: Int, focused: Boolean) = focused || sdk < 33

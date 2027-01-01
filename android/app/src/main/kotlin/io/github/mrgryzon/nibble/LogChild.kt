// SPDX-License-Identifier: GPL-3.0-or-later
package io.github.mrgryzon.nibble

import java.io.IOException
import java.io.InputStreamReader
import kotlin.concurrent.thread

/** Follows what the system writes about the clipboard, and nothing else. */
internal val WATCH_COMMAND = listOf("logcat", "-v", "epoch", "-T", "1", "ClipboardService:*", "*:S")

/**
 * Ends after what is in the log now. The tags are the system's own, which an app sees only if it
 * may read other apps' lines.
 */
internal val PROBE_COMMAND = listOf("logcat", "-d", "ActivityTaskManager:I", "ActivityManager:I", "*:S")

/**
 * One `logcat` process, started without a shell. [line] and [ended] are called on its reader
 * thread; lines are untrusted and must not be kept or logged.
 *
 * [ended] is called exactly once, also after [stop] or if the process cannot be started.
 */
internal class LogChild(
    command: List<String>,
    private val line: (String) -> Unit,
    private val ended: () -> Unit,
) {
    private val process: Process? = try {
        ProcessBuilder(command).redirectErrorStream(true).start()
    } catch (_: IOException) {
        null
    }

    init {
        thread(isDaemon = true, name = "nibble-logcat", block = ::read)
    }

    private fun read() {
        try {
            val reader = InputStreamReader(process?.inputStream ?: return)
            val lines = Lines(line)
            val chars = CharArray(1024)
            while (true) {
                val count = reader.read(chars)
                if (count < 0) break
                lines.add(chars, count)
            }
        } catch (_: IOException) {
            // Killing the process interrupts the read.
        } finally {
            process?.destroy()
            try {
                process?.waitFor()
            } catch (_: InterruptedException) {
                // Nothing interrupts this thread.
            }
            ended()
        }
    }

    /** Kills it; the reader thread reaps it. */
    fun stop() {
        process?.destroy()
    }
}

// SPDX-License-Identifier: GPL-3.0-or-later
package io.github.mrgryzon.nibble

import android.annotation.SuppressLint
import android.content.Context
import kotlinx.coroutines.flow.MutableStateFlow
import kotlinx.coroutines.flow.asStateFlow
import kotlinx.coroutines.flow.update

private const val KEY = "removed_by"

/**
 * The devices that have removed this one and that the user has not dismissed yet: name by
 * device ID. Saved only if the app is not open when it happens, so that it is still said after
 * the process has ended. Main thread.
 */
internal object Removals {
    private val mutableLines = MutableStateFlow<Map<String, String>>(emptyMap())
    val lines = mutableLines.asStateFlow()

    /** The main window is on the screen. */
    var appOpen = false

    fun add(context: Context, id: String, name: String) {
        mutableLines.update { it + (id to name) }
        if (!appOpen) save(context, saved(context) + (id to name))
    }

    fun load(context: Context) = mutableLines.update { saved(context) + it }

    fun dismiss(context: Context, id: String) {
        mutableLines.update { it - id }
        val saved = saved(context)
        if (id in saved) save(context, saved - id)
    }

    // A cleaned name and an ID hold no line break.
    private fun saved(context: Context): Map<String, String> =
        preferences(context).getStringSet(KEY, null).orEmpty()
            .associate { it.substringBefore('\n') to it.substringAfter('\n') }

    @SuppressLint("UseKtx") // As in saveSyncWanted.
    private fun save(context: Context, lines: Map<String, String>) = preferences(context).edit()
        .putStringSet(KEY, lines.map { "${it.key}\n${it.value}" }.toSet())
        .apply()
}

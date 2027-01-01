// SPDX-License-Identifier: GPL-3.0-or-later
package io.github.mrgryzon.nibble

import androidx.compose.foundation.lazy.LazyListState
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.setValue
import androidx.lifecycle.ViewModel
import androidx.lifecycle.viewModelScope
import kotlinx.coroutines.Job
import kotlinx.coroutines.launch

/**
 * The place in another device's folders. It outlives a rotation and nothing else: names are
 * never saved, so after the end of the process it starts at the top.
 */
internal class BrowseModel : ViewModel() {
    var peer = ""
        private set
    var browsing by mutableStateOf(Browsing())
        private set

    /** The scroll position of each level. */
    private val scrolls = mutableListOf<LazyListState>()
    private var request: Job? = null
    private var blocked: Problem? = null

    fun scroll(depth: Int): LazyListState {
        while (scrolls.size <= depth) scrolls += LazyListState()
        return scrolls[depth]
    }

    /** Starts at the top of [device]'s folders, unless we are there already. */
    fun enter(device: String, blockedBy: Problem?) {
        if (peer == device) return
        leave()
        peer = device
        blocked = blockedBy
        if (blockedBy == null) load() else browsing = browsing.block(blockedBy)
    }

    /** Leaving the page gives up the request and forgets the place. */
    fun leave() {
        request?.cancel()
        request = null
        scrolls.clear()
        peer = ""
        browsing = Browsing()
    }

    /** The device's state changed. */
    fun changed(now: Problem?) {
        if (blocked == now) return
        blocked = now
        if (now != null) {
            request?.cancel()
            browsing = browsing.block(now)
        } else if (browsing.top.stale) {
            load()
        }
    }

    fun load() {
        if (blocked != null) return
        request?.cancel()
        browsing = browsing.ask()
        val level = browsing.top
        val device = peer
        request = viewModelScope.launch {
            val result = NodeRunner.browse(device, level.folder, level.path)
            browsing = browsing.answer(level.asked, shown(result))
        }
    }

    /** A folder opens; a file is chosen or left. False: too many are chosen. */
    fun activate(index: Int): Boolean {
        val below = browsing.open(index)
        if (below == null) {
            browsing = browsing.toggle(index) ?: return false
        } else {
            browsing = below
            // A folder seen before on this level has its own position.
            while (scrolls.size > browsing.depth) scrolls.removeAt(scrolls.lastIndex)
            load()
        }
        return true
    }

    /** One folder up; false at the top. */
    fun up(): Boolean {
        val above = browsing.up() ?: return false
        request?.cancel()
        browsing = above
        if (browsing.top.stale) load()
        return true
    }

    /** Copies the chosen files into the folder for received files. */
    fun copy(): Boolean {
        val level = browsing.top
        val files = level.chosenFiles()
        if (files.isEmpty()) return true
        val started = NodeRunner.copyFiles(peer, level.folder, level.path, files)
        if (started) browsing = browsing.clearChosen()
        return started
    }
}

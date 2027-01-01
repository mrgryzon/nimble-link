// SPDX-License-Identifier: GPL-3.0-or-later
package io.github.mrgryzon.nibble

import android.text.format.Formatter
import android.widget.Toast
import androidx.activity.compose.BackHandler
import androidx.compose.foundation.clickable
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.BoxWithConstraints
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.heightIn
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.lazy.LazyColumn
import androidx.compose.foundation.rememberScrollState
import androidx.compose.foundation.selection.toggleable
import androidx.compose.foundation.verticalScroll
import androidx.compose.material3.Button
import androidx.compose.material3.Checkbox
import androidx.compose.material3.CircularProgressIndicator
import androidx.compose.material3.HorizontalDivider
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.Text
import androidx.compose.runtime.Composable
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.key
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.platform.LocalResources
import androidx.compose.ui.res.pluralStringResource
import androidx.compose.ui.res.stringResource
import androidx.compose.ui.semantics.LiveRegionMode
import androidx.compose.ui.semantics.Role
import androidx.compose.ui.semantics.liveRegion
import androidx.compose.ui.semantics.semantics
import androidx.compose.ui.text.style.TextOverflow
import androidx.compose.ui.unit.dp
import io.github.mrgryzon.nibble.core.ffi.ListingEntry
import io.github.mrgryzon.nibble.core.ffi.PeerInfo

/** "Browse files": the shared folders of another device, and what is in them. */
@Composable
internal fun BrowseScreen(peer: PeerInfo, model: BrowseModel, onLeave: () -> Unit) {
    val context = LocalContext.current
    val device = LocalResources.current.shownName(peer.name, peer.kind)
    val now = blocked(peer.state, peer.mayBrowse)
    LaunchedEffect(peer.id, now) {
        model.enter(peer.id, now)
        model.changed(now)
    }
    BackHandler { if (!model.up()) onLeave() }
    val browsing = model.browsing
    val level = browsing.top
    val unnamed = stringResource(R.string.browse_unnamed)

    Frame(level.name?.let { shownName(it, unnamed) } ?: stringResource(R.string.browse)) { modifier ->
        BoxWithConstraints(modifier) {
            val transfers = maxHeight / 3
            Column(Modifier.fillMaxSize()) {
                Box(Modifier.padding(horizontal = 16.dp).padding(bottom = 4.dp)) { Sub(device) }
                Column(Modifier.weight(1f).fillMaxWidth()) {
                    when (val content = level.shown) {
                        Shown.Loading -> Loading()
                        is Shown.Failed -> Failed(content.problem, device, now == null, model::load)
                        is Shown.Listed -> Listed(content, browsing.depth, level.chosen, model)
                    }
                }
                // What is copied shows here, without taking the list's place.
                Column(
                    Modifier.fillMaxWidth().heightIn(max = transfers)
                        .verticalScroll(rememberScrollState()).padding(horizontal = 16.dp),
                    verticalArrangement = Arrangement.spacedBy(8.dp),
                ) {
                    Transfers(peer.id)
                    OutcomeMessage(peer.id)
                }
                if (level.hasFiles) {
                    HorizontalDivider()
                    Row(
                        Modifier.fillMaxWidth().padding(16.dp),
                        horizontalArrangement = Arrangement.spacedBy(16.dp),
                        verticalAlignment = Alignment.CenterVertically,
                    ) {
                        Text(
                            stringResource(R.string.browse_selected, level.chosen.size),
                            Modifier.weight(1f).semantics { liveRegion = LiveRegionMode.Polite },
                        )
                        Button(
                            {
                                if (!model.copy()) {
                                    Toast.makeText(context, R.string.browse_failed_title, Toast.LENGTH_SHORT)
                                        .show()
                                }
                            },
                            enabled = level.chosen.isNotEmpty(),
                        ) { Text(stringResource(R.string.action_copy_here)) }
                    }
                }
            }
        }
    }
}

@Composable
private fun Said(text: String) =
    Text(text, Modifier.padding(horizontal = 16.dp, vertical = 8.dp))

@Composable
private fun Loading() {
    Column(Modifier.fillMaxSize(), Arrangement.Center, Alignment.CenterHorizontally) {
        CircularProgressIndicator()
        Said(stringResource(R.string.browse_loading))
    }
}

@Composable
private fun Failed(problem: Problem, device: String, retry: Boolean, onRetry: () -> Unit) {
    val title = when (problem) {
        Problem.NOT_SHARED -> stringResource(R.string.browse_not_shared_title)
        Problem.NOT_AVAILABLE -> stringResource(R.string.browse_not_available_title)
        Problem.BUSY -> stringResource(R.string.browse_busy_title, device)
        Problem.LOST -> stringResource(R.string.browse_lost_title)
        Problem.INVALID -> stringResource(R.string.browse_failed_title)
    }
    val what = when (problem) {
        Problem.NOT_SHARED -> stringResource(R.string.browse_not_shared, device)
        Problem.NOT_AVAILABLE -> stringResource(R.string.browse_not_available)
        Problem.BUSY -> stringResource(R.string.browse_busy)
        Problem.LOST -> stringResource(R.string.browse_lost, device)
        Problem.INVALID -> stringResource(R.string.browse_invalid, device)
    }
    Column(
        Modifier.fillMaxSize().verticalScroll(rememberScrollState()),
        Arrangement.Center,
        Alignment.CenterHorizontally,
    ) {
        Text(
            title,
            Modifier.padding(horizontal = 16.dp).semantics { liveRegion = LiveRegionMode.Polite },
            style = MaterialTheme.typography.titleLarge,
        )
        Said(what)
        if (retry) Button(onRetry) { Text(stringResource(R.string.action_try_again)) }
    }
}

@Composable
private fun Listed(listing: Shown.Listed, depth: Int, chosen: Set<Int>, model: BrowseModel) {
    val context = LocalContext.current
    val tooMany = stringResource(R.string.browse_too_many, MAX_FILES)
    if (listing.more) Said(stringResource(R.string.browse_more))
    if (listing.leftOut > 0u) {
        val count = listing.leftOut.toInt()
        Said(pluralStringResource(R.plurals.browse_left_out, count, count))
    }
    if (listing.entries.isEmpty()) {
        Column(Modifier.fillMaxSize(), Arrangement.Center, Alignment.CenterHorizontally) {
            Said(stringResource(if (depth == 0) R.string.shared_none else R.string.browse_empty))
        }
        return
    }
    LazyColumn(Modifier.fillMaxSize(), state = model.scroll(depth)) {
        // The index, not the name: keys can end up in saved state.
        items(listing.entries.size, key = { it }) { index ->
            Entry(listing.entries[index], index in chosen) {
                if (!model.activate(index)) Toast.makeText(context, tooMany, Toast.LENGTH_SHORT).show()
            }
        }
    }
}

/** A folder opens, a file is chosen; the row reads as a whole. */
@Composable
private fun Entry(entry: ListingEntry, chosen: Boolean, onClick: () -> Unit) {
    val context = LocalContext.current
    val touch = if (entry.folder) {
        Modifier.clickable(role = Role.Button, onClick = onClick)
    } else {
        Modifier.toggleable(chosen, role = Role.Checkbox, onValueChange = { onClick() })
    }
    val size = if (entry.folder) null else Formatter.formatShortFileSize(context, entry.size.toLong())
    val changed = if (entry.modifiedMs > 0) day(entry.modifiedMs / 1000) else null
    val detail = listOfNotNull(size, changed).joinToString(" · ")
    Row(
        touch.fillMaxWidth().heightIn(min = 56.dp).padding(horizontal = 16.dp, vertical = 8.dp),
        verticalAlignment = Alignment.CenterVertically,
    ) {
        Tile(
            if (entry.folder) R.drawable.ic_folder else R.drawable.ic_file,
            if (entry.folder) Tone.ON else Tone.OFF,
            description = stringResource(if (entry.folder) R.string.browse_folder else R.string.browse_file),
        )
        Column(Modifier.weight(1f).padding(horizontal = 16.dp)) {
            // Cut in the middle, so that the extension stays.
            Text(
                shownName(entry.name, stringResource(R.string.browse_unnamed)),
                maxLines = 1,
                overflow = TextOverflow.MiddleEllipsis,
            )
            if (detail.isNotEmpty()) Sub(detail)
        }
        // Drawn anew for each state: when a copy cleared the choice, the animated box kept its
        // tick on screen, though it had the new state.
        if (!entry.folder) key(chosen) { Checkbox(chosen, onCheckedChange = null) }
    }
}

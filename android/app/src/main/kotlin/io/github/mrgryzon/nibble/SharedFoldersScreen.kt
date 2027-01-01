// SPDX-License-Identifier: GPL-3.0-or-later
package io.github.mrgryzon.nibble

import android.net.Uri
import android.provider.DocumentsContract
import androidx.activity.compose.rememberLauncherForActivityResult
import androidx.activity.result.contract.ActivityResultContracts
import androidx.compose.material3.Button
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.Text
import androidx.compose.runtime.Composable
import androidx.compose.runtime.collectAsState
import androidx.compose.runtime.getValue
import androidx.compose.runtime.key
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.produceState
import androidx.compose.runtime.remember
import androidx.compose.runtime.rememberCoroutineScope
import androidx.compose.runtime.setValue
import androidx.compose.ui.Modifier
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.res.stringResource
import androidx.compose.ui.semantics.LiveRegionMode
import androidx.compose.ui.semantics.contentDescription
import androidx.compose.ui.semantics.liveRegion
import androidx.compose.ui.semantics.semantics
import io.github.mrgryzon.nibble.core.ffi.SharedFolder
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.delay
import kotlinx.coroutines.launch
import kotlinx.coroutines.withContext

/** How often the page looks whether its folders are still there. */
private const val LOOK_MS = 3_000L

/** "Shared folders": what other devices may look through. */
@Composable
internal fun SharedFoldersScreen() {
    val context = LocalContext.current.applicationContext
    val folders by NodeRunner.shared.collectAsState()
    val scope = rememberCoroutineScope()
    var problem by remember { mutableStateOf<ShareProblem?>(null) }
    // A folder can be deleted or a card taken out while the page is up.
    val gone by produceState(emptySet<UInt>(), folders) {
        val trees = SharedTrees(context)
        while (true) {
            value = withContext(Dispatchers.IO) {
                folders.orEmpty().filterNot { trees.available(it.location) }.map { it.id }.toSet()
            }
            delay(LOOK_MS)
        }
    }
    val pick = rememberLauncherForActivityResult(ActivityResultContracts.OpenDocumentTree()) { tree ->
        if (tree != null) scope.launch { problem = NodeRunner.shareFolder(context, tree) }
    }
    Page(R.string.shared_folders) {
        Line(stringResource(R.string.shared_what))
        val list = folders
        if (list == null) {
            Line(stringResource(R.string.files_folder_needs_sync))
            return@Page
        }
        if (list.isEmpty()) Line(stringResource(R.string.shared_none))
        if (list.isNotEmpty()) {
            Group {
                list.forEachIndexed { index, folder ->
                    key(folder.id) {
                        if (index > 0) Divide()
                        Folder(folder, folder.id in gone) {
                            problem = null
                            scope.launch { NodeRunner.unshareFolder(context, folder.id) }
                        }
                    }
                }
            }
        }
        Button({
            problem = null
            pick.launch(null)
        }) {
            ButtonIcon(R.drawable.ic_add)
            Text(stringResource(R.string.action_add_folder))
        }
        problem?.let {
            Text(
                stringResource(it.words),
                Modifier.semantics { liveRegion = LiveRegionMode.Polite },
                color = MaterialTheme.colorScheme.error,
            )
        }
    }
}

private val ShareProblem.words: Int
    get() = when (this) {
        ShareProblem.MISSING -> R.string.share_missing
        ShareProblem.ROOT -> R.string.share_root
        ShareProblem.HOME -> R.string.share_home
        ShareProblem.HIDDEN -> R.string.share_hidden
        ShareProblem.PROTECTED -> R.string.share_protected
        ShareProblem.PATH -> R.string.share_path
        ShareProblem.ALREADY -> R.string.share_already
        ShareProblem.TOO_MANY -> R.string.share_too_many
        ShareProblem.UNSUPPORTED -> R.string.share_unsupported
        ShareProblem.NOT_RUNNING -> R.string.files_folder_needs_sync
    }

@Composable
private fun Folder(folder: SharedFolder, gone: Boolean, onRemove: () -> Unit) {
    val name = shownName(folder.name, stringResource(R.string.browse_unnamed))
    val card = stringResource(R.string.files_folder_card)
    val place = remember(folder.location) {
        runCatching {
            folderPath(DocumentsContract.getTreeDocumentId(Uri.parse(folder.location)), card)
        }.getOrDefault("")
    }
    val remove = stringResource(R.string.shared_stop, name)
    Item(
        leading = { Tile(R.drawable.ic_folder) },
        trailing = {
            TextAction(
                stringResource(R.string.action_remove),
                onRemove,
                Modifier.semantics { contentDescription = remove },
            )
        },
    ) {
        Title(name, maxLines = 2)
        Sub(cleanText(place, Int.MAX_VALUE))
        if (gone) {
            Text(
                stringResource(R.string.browse_not_available_title),
                color = MaterialTheme.colorScheme.error,
            )
        }
    }
}

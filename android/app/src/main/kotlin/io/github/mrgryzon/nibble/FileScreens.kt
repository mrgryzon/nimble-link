// SPDX-License-Identifier: GPL-3.0-or-later
package io.github.mrgryzon.nibble

import android.content.ActivityNotFoundException
import android.content.Context
import android.net.Uri
import android.provider.DocumentsContract
import android.text.format.Formatter
import android.widget.Toast
import androidx.activity.compose.rememberLauncherForActivityResult
import androidx.activity.result.contract.ActivityResultContracts
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.FlowRow
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.heightIn
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.size
import androidx.compose.foundation.selection.selectableGroup
import androidx.compose.material3.Button
import androidx.compose.material3.FilledTonalButton
import androidx.compose.material3.Icon
import androidx.compose.material3.LinearProgressIndicator
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.Text
import androidx.compose.runtime.Composable
import androidx.compose.runtime.collectAsState
import androidx.compose.runtime.getValue
import androidx.compose.runtime.key
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.rememberCoroutineScope
import androidx.compose.runtime.setValue
import androidx.compose.ui.Modifier
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.platform.LocalDensity
import androidx.compose.ui.platform.LocalResources
import androidx.compose.ui.res.painterResource
import androidx.compose.ui.res.pluralStringResource
import androidx.compose.ui.res.stringResource
import androidx.compose.ui.semantics.LiveRegionMode
import androidx.compose.ui.semantics.liveRegion
import androidx.compose.ui.semantics.semantics
import androidx.compose.ui.text.style.TextAlign
import androidx.compose.ui.text.style.TextOverflow
import androidx.compose.ui.unit.dp
import io.github.mrgryzon.nibble.core.ffi.FileAccess
import io.github.mrgryzon.nibble.core.ffi.FileTransfer
import io.github.mrgryzon.nibble.core.ffi.PeerGrantsChange
import io.github.mrgryzon.nibble.core.ffi.PeerInfo
import io.github.mrgryzon.nibble.core.ffi.PeerState
import kotlinx.coroutines.launch

/** "Send files" and "Browse files", and why one of them cannot be used. */
@Composable
internal fun DeviceActions(peer: PeerInfo, changeable: Boolean, why: String?, onBrowse: () -> Unit) {
    val context = LocalContext.current
    val pick = rememberLauncherForActivityResult(ActivityResultContracts.OpenMultipleDocuments()) {
        if (it.isNotEmpty()) sendFiles(context, peer.id, it)
    }
    // HIDDEN is an older version: neither side can do anything with it.
    val row = browseRow(peer.state, peer.mayBrowse)
    val send: @Composable (Modifier) -> Unit = { modifier ->
        Button({ pick.launch(arrayOf("*/*")) }, modifier.heightIn(min = 48.dp), enabled = changeable) {
            ButtonIcon(R.drawable.ic_upload)
            Text(stringResource(R.string.action_send_files))
        }
    }
    val browse: @Composable (Modifier) -> Unit = { modifier ->
        if (row != BrowseRow.HIDDEN) {
            FilledTonalButton(onBrowse, modifier.heightIn(min = 48.dp), enabled = row == BrowseRow.OPEN) {
                ButtonIcon(R.drawable.ic_folder)
                Text(stringResource(R.string.browse))
            }
        }
    }
    Column(verticalArrangement = Arrangement.spacedBy(8.dp)) {
        // Under each other where a large font leaves no room beside.
        if (LocalDensity.current.fontScale > 1.3f) {
            send(Modifier.fillMaxWidth())
            browse(Modifier.fillMaxWidth())
        } else {
            Row(horizontalArrangement = Arrangement.spacedBy(8.dp)) {
                send(Modifier.weight(1f))
                browse(Modifier.weight(1f))
            }
        }
        val name = LocalResources.current.shownName(peer.name, peer.kind)
        val reasons = listOfNotNull(
            why,
            when (row) {
                BrowseRow.NOT_ALLOWED -> stringResource(R.string.browse_not_shared, name)
                BrowseRow.NOT_CONNECTED -> stringResource(R.string.browse_offline)
                else -> null
            },
        )
        reasons.forEach {
            Text(
                it,
                Modifier.fillMaxWidth(),
                style = MaterialTheme.typography.bodyMedium,
                textAlign = TextAlign.Center,
            )
        }
    }
}

@Composable
internal fun ButtonIcon(icon: Int) =
    Icon(painterResource(icon), null, Modifier.padding(end = 8.dp).size(20.dp))

/** On a device's page: what happens with its files, and whether it may look through ours. */
@Composable
internal fun DeviceFiles(peer: PeerInfo, changeable: Boolean, onShared: () -> Unit) {
    val shared by NodeRunner.shared.collectAsState()
    Heading(R.string.files)
    Group {
        Item(leading = { Tile(R.drawable.ic_download, Tone.AMBER) }) {
            Title(stringResource(R.string.files_from_device))
        }
        Column(Modifier.selectableGroup()) {
            listOf(
                FileAccess.SAVE to R.string.files_save,
                FileAccess.ASK to R.string.files_ask,
                FileAccess.OFF to R.string.files_off,
            ).forEach { (access, label) ->
                ChoiceRow(stringResource(label), peer.files == access, changeable) {
                    NodeRunner.changeGrants(peer.id, PeerGrantsChange(files = access))
                }
            }
        }
        if (browseRow(peer.state, peer.mayBrowse) != BrowseRow.HIDDEN) {
            Divide()
            SwitchRow(stringResource(R.string.may_browse), peer.browse, changeable, R.drawable.ic_folder) {
                NodeRunner.changeGrants(peer.id, PeerGrantsChange(browse = it))
            }
            if (peer.browse && shared?.isEmpty() == true) {
                Column(Modifier.padding(horizontal = 14.dp, vertical = 8.dp)) {
                    Sub(stringResource(R.string.shared_none))
                    TextAction(stringResource(R.string.action_share_a_folder), onShared)
                }
            }
        }
    }
}

/** Says that the files are being looked at: copying some takes a while. */
internal fun sendFiles(context: Context, deviceId: String, uris: List<Uri>) {
    Toast.makeText(context, R.string.files_preparing, Toast.LENGTH_SHORT).show()
    SyncService.sendFiles(context, deviceId, uris)
}

/** The transfers with [device], or all of them; nothing when there are none. */
@Composable
internal fun Transfers(device: String? = null) {
    val transfers by NodeRunner.transfers.collectAsState()
    val peers by NodeRunner.peers.collectAsState()
    transfers.filter { device == null || it.peer == device }.forEach { transfer ->
        // Progress comes often: each row is updated, not built anew.
        key(transfer.id) {
            val peer = peers.find { it.id == transfer.peer }
            val name = LocalResources.current.shownName(
                peer?.name.orEmpty(),
                peer?.kind ?: io.github.mrgryzon.nibble.core.ffi.DeviceKind.UNSPECIFIED,
            )
            Transfer(transfer, name, peer?.state == PeerState.CONNECTED)
        }
    }
}

@Composable
private fun Transfer(transfer: FileTransfer, device: String, connected: Boolean) {
    val context = LocalContext.current
    val doing = doing(transfer, connected)
    fun size(bytes: ULong) = Formatter.formatShortFileSize(context, bytes.toLong())
    Group {
        Item(
            leading = {
                if (transfer.incoming) {
                    Tile(R.drawable.ic_download, Tone.AMBER)
                } else {
                    Tile(R.drawable.ic_upload)
                }
            },
        ) {
            Title(stringResource(if (transfer.incoming) R.string.files_from else R.string.files_to, device), maxLines = 2)
            FileName(transfer.names.firstOrNull().orEmpty())
            if (transfer.names.size > 1) {
                Text(stringResource(R.string.files_more_lines, transfer.names.size - 1))
            }
            LinearProgressIndicator(
                progress = { progress(transfer.doneBytes, transfer.totalBytes) },
                modifier = Modifier.fillMaxWidth().padding(vertical = 8.dp),
            )
            Sub(stringResource(R.string.files_size_of, size(transfer.doneBytes), size(transfer.totalBytes)))
            Sub(
                stringResource(
                    when (doing) {
                        Doing.ASKING_HERE -> R.string.files_state_asking
                        Doing.WAITING_DEVICE -> R.string.files_state_waiting_device
                        Doing.WAITING_ANSWER -> R.string.files_state_waiting_answer
                        Doing.WAITING -> R.string.files_state_waiting
                        Doing.SENDING -> R.string.files_state_sending
                        Doing.RECEIVING -> R.string.files_state_receiving
                    },
                ),
            )
            FlowRow {
                if (doing == Doing.ASKING_HERE) {
                    TextAction(stringResource(R.string.action_accept), { NodeRunner.answerFiles(transfer.id, true) })
                    TextAction(stringResource(R.string.action_decline), { NodeRunner.answerFiles(transfer.id, false) })
                } else {
                    TextAction(stringResource(R.string.action_cancel), { NodeRunner.cancelFiles(transfer.id) })
                }
            }
        }
    }
}

/** A name from anywhere: plain text on one line, cut in the middle so the extension stays. */
@Composable
private fun FileName(name: String) = Text(
    cleanText(name, Int.MAX_VALUE),
    maxLines = 1,
    overflow = TextOverflow.MiddleEllipsis,
)

private const val OUTCOME_NAME_CHARS = 60
private const val OUTCOME_LINES = 10

/** The last transfer that is over (with [device], or any), until dismissed. */
@Composable
internal fun OutcomeMessage(device: String? = null) {
    val outcome by NodeRunner.outcome.collectAsState()
    val peers by NodeRunner.peers.collectAsState()
    val shown = outcome?.takeIf { device == null || it.peer == device } ?: return
    val context = LocalContext.current
    val resources = LocalResources.current
    val peer = peers.find { it.id == shown.peer }
    val name = resources.shownName(
        peer?.name.orEmpty(),
        peer?.kind ?: io.github.mrgryzon.nibble.core.ffi.DeviceKind.UNSPECIFIED,
    )
    Group {
        Column(Modifier.fillMaxWidth().padding(horizontal = 14.dp, vertical = 10.dp)) {
            Text(
                resources.outcomeTitle(shown, name),
                Modifier.semantics { liveRegion = LiveRegionMode.Polite },
                style = MaterialTheme.typography.titleMedium,
            )
            resources.outcomeLines(shown, OUTCOME_NAME_CHARS, OUTCOME_LINES).forEach { Sub(it) }
            FlowRow {
                val folder = shown.folder
                if (shown.incoming && shown.saved.isNotEmpty() && folder != null) {
                    TextAction(stringResource(R.string.action_open_folder), { openFolder(context, folder) })
                }
                TextAction(stringResource(R.string.action_ok), NodeRunner::dismissOutcome)
            }
        }
    }
}

private fun openFolder(context: Context, folder: String) {
    try {
        context.startActivity(openFolderIntent(folder))
    } catch (_: ActivityNotFoundException) {
        Toast.makeText(context, R.string.files_folder_unusable, Toast.LENGTH_SHORT).show()
    } catch (_: SecurityException) {
        Toast.makeText(context, R.string.files_folder_unusable, Toast.LENGTH_SHORT).show()
    }
}

/** The folder [folder] as words: the default one, or the chosen one's path. */
@Composable
internal fun shownFolder(folder: String): String = if (folder == DEFAULT_FOLDER) {
    folder
} else {
    folderPath(
        DocumentsContract.getTreeDocumentId(Uri.parse(folder)),
        stringResource(R.string.files_folder_card),
    )
}

/** "Received files": where they are saved. */
@Composable
internal fun FolderScreen() {
    val context = LocalContext.current
    val folder by NodeRunner.folder.collectAsState()
    val scope = rememberCoroutineScope()
    var unusable by remember { mutableStateOf(false) }
    fun set(tree: Uri?) {
        scope.launch { unusable = !NodeRunner.setFolder(context.applicationContext, tree) }
    }
    val pick = rememberLauncherForActivityResult(ActivityResultContracts.OpenDocumentTree()) {
        if (it != null) set(it)
    }
    Page(R.string.received_files) {
        val current = folder
        if (current == null) {
            Line(stringResource(R.string.files_folder_needs_sync))
            return@Page
        }
        Group {
            Item(leading = { Tile(R.drawable.ic_download, Tone.AMBER) }) { Title(shownFolder(current)) }
        }
        if (unusable) Line(stringResource(R.string.files_folder_unusable))
        Button({ pick.launch(null) }) { Text(stringResource(R.string.files_folder_change)) }
        if (current != DEFAULT_FOLDER) {
            TextAction(stringResource(R.string.files_folder_default), { set(null) })
        }
        TextAction(stringResource(R.string.action_open_folder), { openFolder(context, current) })
    }
}

// SPDX-License-Identifier: GPL-3.0-or-later
package io.github.mrgryzon.nibble

import android.content.Context
import android.net.Uri
import android.os.Bundle
import android.provider.DocumentsContract
import android.provider.MediaStore
import android.provider.MediaStore.MediaColumns
import android.provider.OpenableColumns
import androidx.compose.foundation.clickable
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.rememberScrollState
import androidx.compose.foundation.verticalScroll
import androidx.compose.material3.AlertDialog
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.Text
import androidx.compose.runtime.Composable
import androidx.compose.runtime.SideEffect
import androidx.compose.ui.Modifier
import androidx.compose.ui.platform.LocalView
import androidx.compose.ui.res.stringResource
import androidx.compose.ui.semantics.Role
import androidx.compose.ui.unit.dp
import io.github.mrgryzon.nibble.core.ffi.PeerInfo
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.withContext

private const val NAMES_SHOWN = 6

/**
 * The names of those of [uris] that we could open without the app that shares them (see
 * OwnAccess.kt), cleaned to be shown. Empty: nothing to ask about. Reads no content.
 */
internal suspend fun namesToAskAbout(context: Context, uris: List<Uri>): List<String> =
    withContext(Dispatchers.IO) {
        uris.filter { ownAccess(context, it) }
            .map { shownName(displayName(context, it), context.getString(R.string.browse_unnamed)) }
    }

private fun ownAccess(context: Context, uri: Uri): Boolean {
    val held = context.contentResolver.persistedUriPermissions
        .filter { it.isReadPermission }
        .map { it.uri }
    return when (uri.authority?.substringAfterLast('@')) {
        MediaStore.AUTHORITY -> mayBeOurItem(mediaOwners(context, uri), context.packageName)
        STORAGE_PROVIDER -> coveredByGrant(uri, held.filter { it.authority == STORAGE_PROVIDER })
        else -> uri in held
    }
}

private fun mediaOwners(context: Context, uri: Uri): List<String?>? = try {
    // Our unfinished files too.
    val query = Bundle().apply {
        putInt(MediaStore.QUERY_ARG_MATCH_PENDING, MediaStore.MATCH_INCLUDE)
    }
    context.contentResolver
        .query(uri, arrayOf(MediaColumns.OWNER_PACKAGE_NAME), query, null)
        ?.use { cursor ->
            val column = cursor.getColumnIndex(MediaColumns.OWNER_PACKAGE_NAME)
            if (column < 0) {
                null
            } else {
                buildList { while (cursor.moveToNext()) add(cursor.getString(column)) }
            }
        }
} catch (_: RuntimeException) {
    null
}

/** The grant is for a tree and what is below it, so the document is compared, not the URI. */
private fun coveredByGrant(uri: Uri, held: List<Uri>): Boolean {
    if (held.isEmpty()) return false
    val granted = held.mapNotNull {
        runCatching { DocumentsContract.getTreeDocumentId(it) }.getOrNull()
            ?: runCatching { DocumentsContract.getDocumentId(it) }.getOrNull()
    }
    // A document URI below a tree names both; one of another form cannot be told.
    val named = listOfNotNull(
        runCatching { DocumentsContract.getTreeDocumentId(uri) }.getOrNull(),
        runCatching { DocumentsContract.getDocumentId(uri) }.getOrNull(),
    )
    return named.isEmpty() || named.any { id -> granted.any { underTree(it, id) } }
}

private fun displayName(context: Context, uri: Uri): String {
    val shown = runCatching {
        context.contentResolver
            .query(uri, arrayOf(OpenableColumns.DISPLAY_NAME), null, null, null)
            ?.use { if (it.moveToFirst()) it.getString(0) else null }
    }.getOrNull()
    return shown ?: uri.lastPathSegment?.substringAfterLast('/').orEmpty()
}

/**
 * The window of [SendFileActivity] and [SendTextActivity]: which device gets it, and, if [ask]
 * is not empty, what is about to be sent and why that is asked. [devices] are tapped to send;
 * without them [onSend] gets a button. [count] is all that is sent, those of [ask] among them.
 */
@Composable
internal fun SendDialog(
    title: String,
    ask: List<String>,
    count: Int,
    onCancel: () -> Unit,
    devices: List<PeerInfo> = emptyList(),
    onDevice: (PeerInfo) -> Unit = {},
    onSend: (() -> Unit)? = null,
) = NibbleTheme {
    AlertDialog(
        onDismissRequest = onCancel,
        title = { Text(title) },
        text = {
            // A tap through another app's window must not answer the question. The Compose view
            // dispatches touches itself and never looks at this, so the dialog's window does.
            val view = LocalView.current
            SideEffect { view.rootView.filterTouchesWhenObscured = ask.isNotEmpty() }
            Column(Modifier.verticalScroll(rememberScrollState())) {
                if (ask.isNotEmpty()) {
                    Text(stringResource(R.string.send_ask_why), Modifier.padding(bottom = 8.dp))
                    ask.take(NAMES_SHOWN).forEach {
                        Text(it, style = MaterialTheme.typography.titleMedium)
                    }
                    val more = count - minOf(ask.size, NAMES_SHOWN)
                    if (more > 0) Text(stringResource(R.string.files_more_lines, more))
                }
                devices.forEach { peer ->
                    Item(
                        Modifier.clickable(role = Role.Button) { onDevice(peer) },
                        leading = { Tile(peer.kind.icon) },
                    ) {
                        Title(LocalView.current.resources.shownName(peer.name, peer.kind))
                        Sub(stringResource(peer.state.label))
                    }
                }
            }
        },
        confirmButton = {
            if (onSend != null) TextAction(stringResource(R.string.action_send), onSend)
        },
        dismissButton = {
            TextAction(stringResource(R.string.action_cancel), onCancel)
        },
    )
}

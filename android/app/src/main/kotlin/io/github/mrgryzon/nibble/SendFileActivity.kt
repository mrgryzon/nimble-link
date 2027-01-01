// SPDX-License-Identifier: GPL-3.0-or-later
package io.github.mrgryzon.nibble

import android.content.Intent
import android.net.Uri
import android.os.Build
import android.os.Bundle
import android.os.Parcelable
import androidx.activity.ComponentActivity
import androidx.activity.compose.setContent
import androidx.compose.ui.res.stringResource
import io.github.mrgryzon.nibble.core.ffi.PeerInfo
import io.github.mrgryzon.nibble.core.ffi.SkipReason
import kotlinx.coroutines.flow.first
import kotlinx.coroutines.launch
import kotlinx.coroutines.withTimeoutOrNull

/**
 * The files another app shares. With several paired devices the user picks one. Exported, so the
 * intent is not trusted: only `content://` URIs of other apps are taken, and what we could open
 * without that app is sent only after a question.
 */
class SendFileActivity : ComponentActivity() {
    private var answered = false

    override fun onCreate(savedInstanceState: Bundle?) {
        super.onCreate(savedInstanceState)
        val uris = sharedFiles(intent).filter { mayRead(this, it) }
        if (uris.isEmpty()) {
            done(SendResult.Skipped(SkipReason.Empty))
            return
        }
        if (uris.size > MAX_FILES) {
            FilesSent.TooMany.show(applicationContext)
            finish()
            return
        }
        if (!syncWanted(this)) {
            done(SendResult.SyncOff)
            return
        }
        SyncService.start(this)
        sends.launch {
            val ask = namesToAskAbout(applicationContext, uris)
            val ready = withTimeoutOrNull(START_WAIT_MS) { NodeRunner.changeable.first { it } }
            if (isFinishing || isDestroyed) return@launch
            val peers = NodeRunner.peers.value
            when {
                ready == null -> done(SendResult.NotRunning)
                peers.isEmpty() -> done(SendResult.NoDevice)
                peers.size == 1 && ask.isEmpty() -> send(peers[0].id, uris)
                else -> choose(peers, uris, ask)
            }
        }
    }

    private fun done(result: SendResult) {
        result.show(applicationContext)
        finish()
    }

    private fun send(deviceId: String, uris: List<Uri>) {
        // A second tap may arrive before the window is gone.
        if (answered) return
        answered = true
        sendFiles(this, deviceId, uris)
        finish()
    }

    private fun choose(peers: List<PeerInfo>, uris: List<Uri>, ask: List<String>) = setContent {
        val one = peers.singleOrNull()
        SendDialog(
            title = if (one == null) {
                stringResource(R.string.send_to)
            } else {
                stringResource(R.string.send_ask_title, resources.shownName(one.name, one.kind))
            },
            ask = ask,
            count = uris.size,
            onCancel = ::finish,
            devices = if (one == null) peers else emptyList(),
            onDevice = { send(it.id, uris) },
            onSend = one?.let { { send(it.id, uris) } },
        )
    }
}

/** The URIs of a share, as far as the intent can be read at all. */
internal fun sharedFiles(intent: Intent): List<Uri> = try {
    @Suppress("DEPRECATION")
    val found: List<Parcelable?> = when (intent.action) {
        Intent.ACTION_SEND -> listOf(
            if (Build.VERSION.SDK_INT >= 33) {
                intent.getParcelableExtra(Intent.EXTRA_STREAM, Uri::class.java)
            } else {
                intent.getParcelableExtra(Intent.EXTRA_STREAM)
            },
        )
        Intent.ACTION_SEND_MULTIPLE -> if (Build.VERSION.SDK_INT >= 33) {
            intent.getParcelableArrayListExtra(Intent.EXTRA_STREAM, Uri::class.java)
        } else {
            intent.getParcelableArrayListExtra(Intent.EXTRA_STREAM)
        }.orEmpty()
        else -> emptyList()
    }
    found.filterIsInstance<Uri>()
} catch (_: RuntimeException) {
    emptyList() // Extras that cannot be unpacked.
}

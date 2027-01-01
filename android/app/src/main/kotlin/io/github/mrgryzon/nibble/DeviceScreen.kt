// SPDX-License-Identifier: GPL-3.0-or-later
package io.github.mrgryzon.nibble

import android.content.res.Resources
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.rememberScrollState
import androidx.compose.foundation.text.selection.SelectionContainer
import androidx.compose.foundation.verticalScroll
import androidx.compose.material3.AlertDialog
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.Text
import androidx.compose.runtime.Composable
import androidx.compose.runtime.collectAsState
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.produceState
import androidx.compose.runtime.saveable.rememberSaveable
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.platform.LocalResources
import androidx.compose.ui.res.stringResource
import androidx.compose.ui.text.TextStyle
import androidx.compose.ui.text.font.FontFamily
import androidx.compose.ui.text.style.TextOverflow
import androidx.compose.ui.unit.dp
import io.github.mrgryzon.nibble.core.ffi.PeerGrantsChange
import io.github.mrgryzon.nibble.core.ffi.PeerInfo
import io.github.mrgryzon.nibble.core.ffi.PeerState
import io.github.mrgryzon.nibble.core.ffi.ReceiveMode
import io.github.mrgryzon.nibble.core.ffi.SendMode
import kotlinx.coroutines.delay

private const val MAX_FINGERPRINT_CHARS = 200

private enum class Ask { NOTHING, SEND_PASSWORDS, RECEIVE_PASSWORDS, REMOVE }

/** One paired device: what goes to and from it, what is known about it, and its removal. */
@Composable
internal fun DeviceScreen(peer: PeerInfo, onBrowse: () -> Unit, onShared: () -> Unit) {
    val changeable by NodeRunner.changeable.collectAsState()
    val state by SyncService.state.collectAsState()
    var ask by rememberSaveable { mutableStateOf(Ask.NOTHING) }
    var passwords by rememberSaveable { mutableStateOf(false) }
    var details by rememberSaveable { mutableStateOf(false) }
    val resources = LocalResources.current
    val name = resources.shownName(peer.name, peer.kind)
    val grants = peer.grants
    // Only what changed: the grants drawn here may be older than the last change.
    fun set(change: PeerGrantsChange) = NodeRunner.changeGrants(peer.id, change)

    Page(name) {
        // First what waits for an answer.
        Transfers(peer.id)
        OutcomeMessage(peer.id)
        val connected = peer.state == PeerState.CONNECTED
        Column(Modifier.fillMaxWidth(), horizontalAlignment = Alignment.CenterHorizontally) {
            Tile(peer.kind.icon, if (connected) Tone.ON else Tone.OFF, 72.dp)
            Box(Modifier.padding(top = 8.dp)) { StatusText(stringResource(peer.state.label), connected) }
        }
        val why = if (changeable) {
            null
        } else {
            when (state) {
                SyncState.Stopped -> R.string.change_needs_sync
                is SyncState.Failed -> R.string.change_failed
                else -> R.string.change_starting
            }
        }
        DeviceActions(peer, changeable, why?.let { stringResource(it) }, onBrowse)
        Heading(R.string.clipboard)
        Group {
            Choices(
                R.drawable.ic_upload,
                stringResource(R.string.grant_send),
                if (grants.send == SendMode.NEVER) Tone.OFF else Tone.ON,
                listOf(
                    SendMode.AUTO to R.string.send_auto,
                    SendMode.MANUAL to R.string.send_manual,
                    SendMode.NEVER to R.string.send_never,
                ),
                grants.send,
                changeable,
            ) { set(PeerGrantsChange(send = it)) }
            Divide()
            Choices(
                R.drawable.ic_download,
                stringResource(R.string.grant_receive),
                if (grants.receive == ReceiveMode.NEVER) Tone.OFF else Tone.ON,
                listOf(
                    ReceiveMode.AUTO to R.string.receive_auto,
                    ReceiveMode.ASK to R.string.receive_ask,
                    ReceiveMode.NEVER to R.string.receive_never,
                ),
                grants.receive,
                changeable,
            ) { set(PeerGrantsChange(receive = it)) }
            if (peer.asks) NoticesOff()
            Divide()
            val summary = when {
                grants.sendSensitive && grants.receiveSensitive -> R.string.passwords_on
                grants.sendSensitive -> R.string.passwords_sending
                grants.receiveSensitive -> R.string.passwords_receiving
                else -> R.string.passwords_off
            }
            ExpandRow(R.drawable.ic_lock, stringResource(R.string.passwords), stringResource(summary), passwords) {
                passwords = !passwords
            }
            if (passwords) {
                Box(Modifier.padding(horizontal = 14.dp, vertical = 4.dp)) { Sub(stringResource(R.string.passwords_what)) }
                // Passwords only go where other text goes.
                SwitchRow(
                    stringResource(R.string.grant_send_passwords),
                    grants.sendSensitive,
                    changeable && grants.send != SendMode.NEVER,
                    what = stringResource(R.string.grant_send_passwords_what),
                ) { on -> if (on) ask = Ask.SEND_PASSWORDS else set(PeerGrantsChange(sendSensitive = false)) }
                SwitchRow(
                    stringResource(R.string.grant_receive_passwords),
                    grants.receiveSensitive,
                    changeable && grants.receive != ReceiveMode.NEVER,
                    what = stringResource(R.string.grant_receive_passwords_what),
                ) { on -> if (on) ask = Ask.RECEIVE_PASSWORDS else set(PeerGrantsChange(receiveSensitive = false)) }
            }
        }
        DeviceFiles(peer, changeable, onShared)
        Group(Modifier.padding(top = 8.dp)) {
            ExpandRow(R.drawable.ic_info, stringResource(R.string.details), null, details) { details = !details }
            if (details) About(peer, name)
        }
        TextAction(
            stringResource(R.string.remove_device),
            { ask = Ask.REMOVE },
            Modifier.align(Alignment.CenterHorizontally),
            enabled = changeable,
            danger = true,
        )
    }

    val close = { ask = Ask.NOTHING }
    when (ask) {
        Ask.NOTHING -> Unit
        Ask.SEND_PASSWORDS -> Question(
            stringResource(R.string.confirm_send_passwords, name),
            R.string.passwords_what,
            R.string.action_turn_on,
            close,
        ) { set(PeerGrantsChange(sendSensitive = true)) }
        Ask.RECEIVE_PASSWORDS -> Question(
            stringResource(R.string.confirm_receive_passwords, name),
            R.string.passwords_what,
            R.string.action_turn_on,
            close,
        ) { set(PeerGrantsChange(receiveSensitive = true)) }
        Ask.REMOVE -> Question(
            stringResource(R.string.remove_title, name),
            R.string.remove_text,
            R.string.action_remove,
            close,
        ) { NodeRunner.unpair(peer.id) }
    }
}

/** Says that a copy that waits will not be announced. */
@Composable
private fun NoticesOff() {
    val context = LocalContext.current
    // Changed in the system settings, which tell nothing.
    val off by produceState(clipNoticesOff(context)) {
        while (true) {
            delay(1_000)
            value = clipNoticesOff(context)
        }
    }
    if (!off) return
    Column(Modifier.padding(horizontal = 14.dp, vertical = 4.dp)) {
        Sub(stringResource(R.string.notifications_off))
        TextAction(stringResource(R.string.action_open_settings), { openAppSettings(context) })
    }
}

@Composable
private fun About(peer: PeerInfo, name: String) {
    val resources = LocalResources.current
    // "Last seen" moves on.
    val now by produceState(System.currentTimeMillis() / 1000) {
        while (true) {
            delay(10_000)
            value = System.currentTimeMillis() / 1000
        }
    }
    val lastSeen = if (peer.state == PeerState.CONNECTED) {
        stringResource(R.string.seen_now)
    } else {
        seen(now, peer.lastSeenUnix?.toLong()).text(resources)
    }
    SelectionContainer {
        Column {
            Fact(R.string.device_name, name)
            Fact(R.string.device_kind, resources.shownName("", peer.kind))
            Fact(R.string.device_seen, lastSeen)
            Fact(
                R.string.device_paired,
                day(peer.pairedAtUnix.toLong()) ?: stringResource(R.string.date_unknown),
            )
            Fingerprint(cleanText(peer.fingerprint, MAX_FINGERPRINT_CHARS))
        }
    }
}

private fun Seen.text(resources: Resources): String = when (this) {
    Seen.Never -> resources.getString(R.string.seen_never)
    Seen.JustNow -> resources.getString(R.string.seen_just_now)
    is Seen.Minutes -> resources.getQuantityString(R.plurals.seen_minutes, count, count)
    is Seen.Hours -> resources.getQuantityString(R.plurals.seen_hours, count, count)
    is Seen.Days -> resources.getQuantityString(R.plurals.seen_days, count, count)
    is Seen.On -> day(unix) ?: resources.getString(R.string.date_unknown)
}

/** A value under its name, in a card. */
@Composable
internal fun Fact(title: Int, value: String) = Fact(stringResource(title), value)

@Composable
internal fun Fact(title: String, value: String, style: TextStyle = MaterialTheme.typography.bodyLarge) {
    Column(Modifier.fillMaxWidth().padding(horizontal = 14.dp, vertical = 8.dp)) {
        Text(title, style = MaterialTheme.typography.labelLarge, color = LocalExtra.current.accentText)
        Text(value, style = style)
    }
}

/** Small and even, so that it usually fits on one line. */
@Composable
internal fun Fingerprint(value: String) = Fact(
    stringResource(R.string.device_fingerprint),
    value,
    MaterialTheme.typography.bodyMedium.copy(fontFamily = FontFamily.Monospace),
)

@Composable
private fun Question(title: String, text: Int, yes: Int, close: () -> Unit, onYes: () -> Unit) {
    AlertDialog(
        onDismissRequest = close,
        // With a long name and a large font the buttons must stay on the screen.
        title = { Text(title, maxLines = 3, overflow = TextOverflow.Ellipsis) },
        text = { Text(stringResource(text), Modifier.verticalScroll(rememberScrollState())) },
        confirmButton = {
            TextAction(stringResource(yes), {
                close()
                onYes()
            })
        },
        dismissButton = { TextAction(stringResource(R.string.action_cancel), close) },
    )
}

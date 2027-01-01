// SPDX-License-Identifier: GPL-3.0-or-later
package io.github.mrgryzon.nibble

import android.content.res.Resources
import androidx.compose.foundation.clickable
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.heightIn
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.size
import androidx.compose.material3.Button
import androidx.compose.material3.Icon
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.Text
import androidx.compose.runtime.Composable
import androidx.compose.runtime.collectAsState
import androidx.compose.runtime.getValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.platform.LocalResources
import androidx.compose.ui.res.painterResource
import androidx.compose.ui.res.stringResource
import androidx.compose.ui.semantics.Role
import androidx.compose.ui.text.style.TextAlign
import androidx.compose.ui.unit.dp
import io.github.mrgryzon.nibble.core.ffi.DeviceKind
import io.github.mrgryzon.nibble.core.ffi.PeerInfo
import io.github.mrgryzon.nibble.core.ffi.PeerState

internal fun Resources.shownName(name: String, kind: DeviceKind): String =
    deviceName(name, kind) {
        getString(
            when (it) {
                DeviceKind.PHONE -> R.string.kind_phone
                DeviceKind.TABLET -> R.string.kind_tablet
                DeviceKind.DESKTOP -> R.string.kind_desktop
                DeviceKind.LAPTOP -> R.string.kind_laptop
                DeviceKind.UNSPECIFIED -> R.string.kind_unknown
            },
        )
    }

/** Why no device can be added now, or null. */
private fun pairingBlocked(state: SyncState): Int? = when (state) {
    SyncState.Stopped -> R.string.pair_needs_sync
    SyncState.Starting -> R.string.pair_starting
    SyncState.NoWifi -> R.string.pair_no_wifi
    is SyncState.Failed -> R.string.pair_sync_failed
    is SyncState.Running -> R.string.pair_blocked.takeIf { state.blocked }
    // Pairing works while silent: the core opens for it.
    is SyncState.Silent -> R.string.pair_blocked.takeIf { state.blocked }
}

/** The paired devices and the button that leads to adding one. */
@Composable
internal fun DevicesSection(onOpen: (String) -> Unit, onAdd: () -> Unit) {
    val peers by NodeRunner.peers.collectAsState()
    val state by SyncService.state.collectAsState()
    val why = pairingBlocked(state)
    Heading(R.string.devices)
    if (peers.isEmpty()) {
        Column(
            Modifier.fillMaxWidth().padding(vertical = 8.dp),
            verticalArrangement = Arrangement.spacedBy(8.dp),
            horizontalAlignment = Alignment.CenterHorizontally,
        ) {
            EmptyPicture()
            Text(stringResource(R.string.no_devices), style = MaterialTheme.typography.titleMedium)
            Text(
                stringResource(R.string.no_devices_then),
                style = MaterialTheme.typography.bodyMedium,
                textAlign = TextAlign.Center,
            )
        }
    } else {
        Group {
            peers.forEachIndexed { index, peer ->
                if (index > 0) Divide()
                PeerRow(peer) { onOpen(peer.id) }
            }
        }
    }
    Button(onAdd, Modifier.fillMaxWidth().heightIn(min = 48.dp), enabled = why == null) {
        Icon(painterResource(R.drawable.ic_add), null, Modifier.padding(end = 8.dp).size(20.dp))
        Text(stringResource(R.string.add_device))
    }
    why?.let { Line(it) }
}

/** The four ways to pair, each on a page of its own. */
@Composable
internal fun AddScreen(onScan: () -> Unit, onEnter: () -> Unit, onShow: () -> Unit, onPaste: () -> Unit) {
    val state by SyncService.state.collectAsState()
    val why = pairingBlocked(state)
    Page(R.string.add_device) {
        why?.let { Line(it) }
        Group {
            Way(R.drawable.ic_scan, R.string.pair_scan, R.string.way_scan, why == null, onScan)
            Divide()
            Way(R.drawable.ic_keypad, R.string.pair_enter, R.string.way_enter, why == null, onEnter)
            Divide()
            Way(R.drawable.ic_qr, R.string.pair_show, R.string.way_show, why == null, onShow)
            Divide()
            Way(R.drawable.ic_link, R.string.pair_paste, R.string.way_paste, why == null, onPaste)
        }
    }
}

@Composable
private fun Way(icon: Int, title: Int, what: Int, enabled: Boolean, onClick: () -> Unit) =
    NavRow(icon, stringResource(title), stringResource(what), enabled = enabled, onClick = onClick)

internal val PeerState.label: Int
    get() = when (this) {
        PeerState.CONNECTED -> R.string.peer_connected
        PeerState.UNCONFIRMED -> R.string.peer_unconfirmed
        PeerState.OFFLINE -> R.string.peer_offline
    }

internal val DeviceKind.icon: Int
    get() = when (this) {
        DeviceKind.PHONE -> R.drawable.ic_phone
        DeviceKind.TABLET -> R.drawable.ic_tablet
        DeviceKind.LAPTOP -> R.drawable.ic_laptop
        DeviceKind.DESKTOP, DeviceKind.UNSPECIFIED -> R.drawable.ic_desktop
    }

@Composable
private fun PeerRow(peer: PeerInfo, onOpen: () -> Unit) {
    val connected = peer.state == PeerState.CONNECTED
    Item(
        Modifier.clickable(role = Role.Button, onClick = onOpen),
        leading = { Tile(peer.kind.icon, if (connected) Tone.ON else Tone.OFF) },
        trailing = {
            Icon(painterResource(R.drawable.ic_chevron), null, Modifier.size(20.dp))
        },
    ) {
        Title(LocalResources.current.shownName(peer.name, peer.kind), maxLines = 2)
        StatusText(stringResource(peer.state.label), connected)
    }
}

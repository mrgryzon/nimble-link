// SPDX-License-Identifier: GPL-3.0-or-later
package io.github.mrgryzon.nibble

import android.content.res.Resources
import android.os.PowerManager
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.text.selection.SelectionContainer
import androidx.compose.material3.Button
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.Text
import androidx.compose.runtime.Composable
import androidx.compose.runtime.collectAsState
import androidx.compose.runtime.getValue
import androidx.compose.runtime.produceState
import androidx.compose.ui.Modifier
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.platform.LocalResources
import androidx.compose.ui.res.stringResource
import androidx.compose.ui.unit.dp
import io.github.mrgryzon.nibble.core.ffi.DeviceIdentity
import io.github.mrgryzon.nibble.core.ffi.Diagnostics
import io.github.mrgryzon.nibble.core.ffi.PeerInfo
import io.github.mrgryzon.nibble.core.ffi.PeerState
import io.github.mrgryzon.nibble.core.ffi.PinFailureKind
import io.github.mrgryzon.nibble.core.ffi.SessionDiag
import io.github.mrgryzon.nibble.core.ffi.SessionEnd
import io.github.mrgryzon.nibble.core.ffi.Via
import io.github.mrgryzon.nibble.core.ffi.version
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.delay
import kotlinx.coroutines.withContext

private const val MAX_TEXT_CHARS = 200
private const val MAX_ERRORS = 10

/** What has no signal of its own, asked for every few seconds. */
private data class Polled(
    val node: Pair<DeviceIdentity, Diagnostics>?,
    val blocked: Boolean,
    val batteryExempt: Boolean,
)

/** Why it is not syncing, then the facts. Never content, and nothing is sent anywhere. */
@Composable
internal fun DiagnosticsScreen(onWhere: () -> Unit) {
    val context = LocalContext.current
    val state by SyncService.state.collectAsState()
    val peers by NodeRunner.peers.collectAsState()
    val problems by NodeRunner.problems.collectAsState()
    val power = context.getSystemService(PowerManager::class.java)
    fun poll() = Polled(
        NodeRunner.snapshot(),
        localNetworkBlocked(context),
        power.isIgnoringBatteryOptimizations(context.packageName),
    )
    val polled by produceState(poll(), state) {
        while (true) {
            value = poll()
            delay(2_000)
        }
    }
    // The first call loads the Rust library through JNA, which reads from disk (ADR 0002).
    val rustVersion by produceState("") {
        value = withContext(Dispatchers.IO) { version() }
    }
    val cause = cause(state, polled.blocked, peers, polled.batteryExempt)

    Page(R.string.diagnostics) {
        SelectionContainer {
            Column(verticalArrangement = Arrangement.spacedBy(12.dp)) {
                Why(cause, onWhere)
                Group { Fact(R.string.fact_version, rustVersion) }
                polled.node?.let { (identity, diagnostics) -> Own(identity, diagnostics) }
                if (peers.isNotEmpty()) {
                    Devices(peers, problems, polled.node?.second?.sessions.orEmpty())
                }
                val errors = polled.node?.second?.lastErrors.orEmpty().takeLast(MAX_ERRORS)
                if (errors.isNotEmpty()) {
                    Heading(R.string.last_errors)
                    Group {
                        errors.asReversed().forEach {
                            Text(
                                cleanText(it, MAX_TEXT_CHARS),
                                Modifier.padding(horizontal = 14.dp, vertical = 8.dp),
                                style = MaterialTheme.typography.bodyMedium,
                            )
                        }
                    }
                }
            }
        }
    }
}

/** The cause and what to do. The question is asked only when something is wrong. */
@Composable
private fun Why(cause: Cause, onWhere: () -> Unit) {
    val context = LocalContext.current
    val (title, then) = cause.words(LocalResources.current)
    val fine = cause == Cause.Fine || cause is Cause.ByChoice
    if (!fine) Heading(R.string.why)
    Group {
        Item(
            leading = {
                if (fine) Tile(R.drawable.ic_check) else Tile(R.drawable.ic_warning, Tone.AMBER)
            },
        ) {
            Title(title)
            Sub(then)
            if (cause is Cause.Silent) {
                Button(onWhere) { Text(stringResource(R.string.action_change_where)) }
            }
            if (cause == Cause.Battery) {
                Button({ requestBatteryExemption(context) }) { Text(stringResource(R.string.action_allow)) }
            }
        }
    }
}

@Composable
private fun Own(identity: DeviceIdentity, diagnostics: Diagnostics) {
    val resources = LocalResources.current
    Heading(R.string.this_device)
    Group {
        Fact(R.string.device_name, resources.shownName(identity.name, identity.kind))
        Fingerprint(cleanText(identity.fingerprint, MAX_TEXT_CHARS))
    }
    // "address:port", the address of IPv6 in brackets.
    val local = diagnostics.localAddress?.takeIf { diagnostics.running } ?: return
    Heading(R.string.network)
    Group {
        Fact(
            R.string.fact_address,
            cleanText(local.substringBeforeLast(':').removeSurrounding("[", "]"), MAX_TEXT_CHARS),
        )
        Fact(R.string.fact_port, cleanText(local.substringAfterLast(':'), MAX_TEXT_CHARS))
    }
}

@Composable
private fun Devices(
    peers: List<PeerInfo>,
    problems: Map<String, LinkProblem>,
    sessions: List<SessionDiag>,
) {
    val resources = LocalResources.current
    Heading(R.string.devices)
    Group {
        peers.forEach { peer ->
            val last = problems[peer.id]?.takeIf { peer.state != PeerState.CONNECTED }
            val via = sessions.find { it.peer == peer.id }?.via
            val lines = listOfNotNull(
                stringResource(peer.state.label),
                stringResource(R.string.clip_by_hand).takeIf { peer.sendsByHand },
                stringResource(R.string.clip_asks).takeIf { peer.asks },
                via?.let { resources.getString(if (it == Via.TCP) R.string.via_tcp else R.string.via_udp) },
                last?.let { resources.getString(R.string.last_connection, resources.getString(it.words)) },
            )
            Fact(resources.shownName(peer.name, peer.kind), lines.joinToString("\n"))
        }
    }
}

private val LinkProblem.words: Int
    get() = when (this) {
        is LinkProblem.Ended -> when (reason) {
            SessionEnd.REPLACED -> R.string.end_replaced
            SessionEnd.PEER_CLOSED -> R.string.end_peer_closed
            SessionEnd.LOCAL_CLOSED -> R.string.end_local_closed
            SessionEnd.CONTROL_STREAM_ENDED -> R.string.end_broken
            SessionEnd.TIMED_OUT -> R.string.end_timed_out
            SessionEnd.PIN_REJECTED -> R.string.end_not_paired
            SessionEnd.ERROR -> R.string.end_error
        }
        is LinkProblem.Pin -> when (kind) {
            PinFailureKind.UNKNOWN_CLIENT -> R.string.end_unknown_key
            PinFailureKind.WRONG_SERVER_KEY -> R.string.end_wrong_key
            PinFailureKind.REJECTED_BY_PEER -> R.string.end_not_paired
        }
    }

/** The cause in a few words, and what to do about it. */
private fun Cause.words(resources: Resources): Pair<String, String> {
    fun words(title: Int, then: Int) = resources.getString(title) to resources.getString(then)
    return when (this) {
        Cause.SyncOff -> words(R.string.why_off, R.string.why_off_then)
        Cause.Starting -> words(R.string.why_starting, R.string.why_starting_then)
        is Cause.Failed -> resources.getString(R.string.why_failed) to
            SyncState.Failed(reason).text(resources) + "\n" + resources.getString(R.string.why_failed_then)
        Cause.NoWifi -> words(R.string.why_no_wifi, R.string.why_no_wifi_then)
        Cause.LocalNetwork -> words(R.string.why_local_network, R.string.why_local_network_then)
        Cause.NoDevices -> words(R.string.why_no_devices, R.string.why_no_devices_then)
        is Cause.Silent -> words(
            why.text,
            when (why) {
                Silence.WAITING -> R.string.why_waiting_then
                Silence.NOT_CHOSEN -> R.string.why_not_chosen_then
                Silence.NO_PERMISSION -> R.string.why_no_permission_then
                Silence.LOCATION_OFF -> R.string.why_location_off_then
            },
        )
        Cause.NoneConnected -> words(R.string.why_none_connected, R.string.why_none_connected_then)
        is Cause.Off -> words(
            when {
                send && receive -> R.string.why_both_off
                send -> R.string.why_send_off
                else -> R.string.why_receive_off
            },
            R.string.why_off_grants_then,
        )
        Cause.Battery -> words(R.string.why_battery, R.string.why_battery_then)
        Cause.Fine -> words(R.string.why_fine, R.string.why_fine_then)
        is Cause.ByChoice -> resources.getString(R.string.why_fine) to listOfNotNull(
            R.string.why_by_hand_then.takeIf { byHand },
            R.string.why_ask_then.takeIf { ask },
        ).joinToString("\n") { resources.getString(it) }
    }
}

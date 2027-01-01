// SPDX-License-Identifier: GPL-3.0-or-later
package io.github.mrgryzon.nibble

import android.os.SystemClock
import androidx.compose.foundation.Canvas
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.ColumnScope
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.size
import androidx.compose.foundation.layout.widthIn
import androidx.compose.foundation.text.KeyboardOptions
import androidx.compose.material3.Button
import androidx.compose.material3.CircularProgressIndicator
import androidx.compose.material3.FilledTonalButton
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.OutlinedTextField
import androidx.compose.material3.Text
import androidx.compose.runtime.Composable
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.produceState
import androidx.compose.runtime.remember
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.geometry.Offset
import androidx.compose.ui.geometry.Size
import androidx.compose.ui.graphics.Color
import androidx.compose.ui.platform.LocalDensity
import androidx.compose.ui.platform.LocalResources
import androidx.compose.ui.platform.LocalWindowInfo
import androidx.compose.ui.res.pluralStringResource
import androidx.compose.ui.res.stringResource
import androidx.compose.ui.semantics.clearAndSetSemantics
import androidx.compose.ui.semantics.contentDescription
import androidx.compose.ui.semantics.semantics
import androidx.compose.ui.text.font.FontFamily
import androidx.compose.ui.text.input.KeyboardType
import androidx.compose.ui.text.style.TextAlign
import androidx.compose.ui.unit.dp
import androidx.compose.ui.unit.min
import io.github.mrgryzon.nibble.core.ffi.PairFailure
import io.github.mrgryzon.nibble.core.ffi.ResponderFailure
import io.github.mrgryzon.nibble.core.ffi.WindowEnd
import kotlin.math.floor
import kotlinx.coroutines.delay

/** Pasting alone starts nothing. The link is not saved anywhere. */
@Composable
internal fun PasteScreen() {
    var link by remember { mutableStateOf("") }
    Page(R.string.pair_paste) {
        Line(stringResource(R.string.paste_hint))
        OutlinedTextField(
            value = link,
            onValueChange = { link = it },
            modifier = Modifier.fillMaxWidth(),
            colors = fieldColors(),
            label = { Text(stringResource(R.string.paste_label)) },
            singleLine = true,
            // A password keyboard neither suggests nor learns what is typed.
            keyboardOptions = KeyboardOptions(
                autoCorrectEnabled = false,
                keyboardType = KeyboardType.Password,
            ),
        )
        Button(
            onClick = {
                val entered = link.trim()
                link = ""
                NodeRunner.pair(entered)
            },
            enabled = link.isNotBlank(),
        ) { Text(stringResource(R.string.action_pair)) }
    }
}

/** Our window: the code and how long it is valid, or why there is none. */
@Composable
internal fun ShowScreen(state: PairingState) {
    Page(R.string.pair_show) {
        when (state) {
            is PairingState.Opening -> CircularProgressIndicator()
            is PairingState.Window -> {
                Code(state)
                SwitchKind(R.string.action_show_digits, NodeRunner::openPairingCode)
            }
            is PairingState.CodeWindow -> {
                Digits(state)
                SwitchKind(R.string.action_show_qr, NodeRunner::openPairingWindow)
            }
            is PairingState.Locked -> Locked(state)
            else -> {
                if (state is PairingState.WindowEnded) Line(stringResource(windowEndText(state.reason)))
                NewCode()
            }
        }
    }
}

@Composable
private fun NewCode() {
    Button({ NodeRunner.openAgain() }) {
        Text(stringResource(R.string.action_new_code))
    }
}

/** To the other kind of window, which replaces this one. */
@Composable
private fun SwitchKind(label: Int, open: () -> Unit) {
    FilledTonalButton(open) { Text(stringResource(label)) }
}

@Composable
private fun ColumnScope.Digits(window: PairingState.CodeWindow) {
    if (window.renewed) Line(stringResource(R.string.code_renewed))
    val spelled = spelled(window.code)
    Text(
        window.code,
        // Wraps between the two groups if a large font needs it.
        Modifier.padding(top = 12.dp).align(Alignment.CenterHorizontally)
            .clearAndSetSemantics { contentDescription = spelled },
        style = MaterialTheme.typography.displayLarge,
        fontFamily = FontFamily.Monospace,
        textAlign = TextAlign.Center,
    )
    val left = countdown(window.expiresAt)
    Line(pluralStringResource(R.plurals.show_expires, left, left))
    Line(stringResource(R.string.code_hint))
    val name = remember { NodeRunner.ownName() }
    if (name != null) Line(stringResource(R.string.code_shown_as, cleanName(name)))
    window.address?.let {
        Text(
            stringResource(R.string.code_address, it),
            style = MaterialTheme.typography.bodySmall,
        )
    }
}

@Composable
private fun Locked(state: PairingState.Locked) {
    val left = countdown(state.until)
    Line(
        if (left > 0) stringResource(R.string.code_locked, left)
        else stringResource(R.string.code_unlocked),
    )
    if (left == 0) SwitchKind(R.string.action_show_digits, NodeRunner::openPairingCode)
    SwitchKind(R.string.action_show_qr, NodeRunner::openPairingWindow)
}

/** The seconds until [time] (elapsed realtime), counting down. */
@Composable
private fun countdown(time: Long): Int {
    val left by produceState(secondsLeft(time), time) {
        while (true) {
            value = secondsLeft(time)
            delay(200)
        }
    }
    return left
}

@Composable
private fun ColumnScope.Code(window: PairingState.Window) {
    Line(stringResource(R.string.show_hint))
    val matrix = remember(window.link) { qrMatrix(window.link) }
    val height = with(LocalDensity.current) { LocalWindowInfo.current.containerSize.height.toDp() }
    val width = with(LocalDensity.current) { LocalWindowInfo.current.containerSize.width.toDp() }
    // Fits the screen in both orientations.
    val side = min(min(width - 32.dp, height * 0.6f), 480.dp)
    val description = stringResource(R.string.show_code_description)
    Canvas(
        Modifier.widthIn(max = side).size(side)
            .align(Alignment.CenterHorizontally)
            .semantics { contentDescription = description },
    ) {
        // Dark on white in both themes. Whole pixels, so that no gaps show between modules.
        drawRect(Color.White)
        val cell = floor(size.width / matrix.width)
        val start = floor((size.width - cell * matrix.width) / 2)
        for (y in 0 until matrix.height) {
            for (x in 0 until matrix.width) {
                if (matrix.get(x, y)) {
                    drawRect(Color.Black, Offset(start + x * cell, start + y * cell), Size(cell, cell))
                }
            }
        }
    }
    val left = countdown(window.expiresAt)
    Line(pluralStringResource(R.plurals.show_expires, left, left))
}

private fun secondsLeft(expiresAt: Long) =
    ((expiresAt - SystemClock.elapsedRealtime() + 999) / 1000).coerceAtLeast(0).toInt()

/** Progress and result of an attempt, in either role. */
@Composable
internal fun ResultScreen(state: PairingState, showedCode: Boolean, onDone: () -> Unit) {
    Page(R.string.pairing) {
        when (state) {
            is PairingState.Success -> {
                val info = state.info
                val name = LocalResources.current.shownName(info.name, info.kind)
                Box(Modifier.align(Alignment.CenterHorizontally)) { StatePicture(Picture.LINKED, 96.dp) }
                Line(stringResource(R.string.paired_with, name))
                Line(stringResource(R.string.paired_key_other, info.peerFingerprintShort))
                Line(stringResource(R.string.paired_key_own, info.ownFingerprintShort))
                Line(stringResource(R.string.paired_check))
                if (!info.peerConfirmed) Line(stringResource(R.string.paired_unconfirmed))
            }
            is PairingState.Failed -> {
                Line(stringResource(errorText(state.error)))
                if (state.freshCode) Line(stringResource(R.string.pair_fresh_code))
                if (showedCode) NewCode()
            }
            else -> {
                CircularProgressIndicator()
                val checking = state is PairingState.Checking
                Line(stringResource(if (checking) R.string.pair_checking else R.string.pair_connecting))
            }
        }
        TextAction(stringResource(if (state.active) R.string.action_cancel else R.string.action_done), onDone)
    }
}

private fun windowEndText(reason: WindowEnd) = when (reason) {
    WindowEnd.EXPIRED -> R.string.window_expired
    WindowEnd.CANCELLED, WindowEnd.REPLACED -> R.string.window_closed
    WindowEnd.INCOMPLETE, WindowEnd.FAILURES -> R.string.window_failed
    // Success shows its own screen.
    WindowEnd.PAIRED -> R.string.window_closed
}

internal fun errorText(error: PairingError): Int = when (error) {
    is PairingError.Link -> when (error.reason) {
        PairFailure.InvalidLink -> R.string.fail_invalid_link
        PairFailure.OwnLink -> R.string.fail_own_link
        PairFailure.NotOnNetwork -> R.string.fail_not_on_network
        PairFailure.Unreachable -> R.string.fail_unreachable
        PairFailure.WrongDevice -> R.string.fail_wrong_device
        is PairFailure.Rejected -> R.string.fail_rejected
        PairFailure.ResponderAuthFailed, PairFailure.BadResponse -> R.string.fail_bad_response
        PairFailure.Timeout -> R.string.fail_timeout
        PairFailure.ConnectionLost -> R.string.fail_connection_lost
        PairFailure.StoreFailed -> R.string.fail_store
        PairFailure.Cancelled -> R.string.fail_cancelled
        // Only a typed code ends like this.
        PairFailure.WrongCode -> R.string.fail_wrong_code
        PairFailure.CodeGone -> R.string.fail_code_gone
        PairFailure.CodeUnsupported -> R.string.fail_code_unsupported
    }
    is PairingError.Typed -> when (error.reason) {
        PairFailure.OwnLink -> R.string.fail_own_device
        PairFailure.Unreachable -> R.string.fail_code_unreachable
        else -> errorText(PairingError.Link(error.reason))
    }
    PairingError.Address -> R.string.fail_address
    is PairingError.Code -> when (error.reason) {
        ResponderFailure.TIMEOUT -> R.string.fail_timeout
        ResponderFailure.PEER_REJECTED, ResponderFailure.BAD_FRAME -> R.string.fail_bad_response
        ResponderFailure.CONNECTION_LOST -> R.string.fail_connection_lost
        ResponderFailure.STORE_FAILED -> R.string.fail_store
        ResponderFailure.CANCELLED -> R.string.fail_cancelled
    }
    PairingError.Busy -> R.string.fail_busy
    PairingError.Stopped -> R.string.fail_stopped
    PairingError.Unavailable -> R.string.fail_unavailable
}

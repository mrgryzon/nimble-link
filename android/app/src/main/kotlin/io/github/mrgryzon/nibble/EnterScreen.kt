// SPDX-License-Identifier: GPL-3.0-or-later
package io.github.mrgryzon.nibble

import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.selection.selectable
import androidx.compose.foundation.text.KeyboardOptions
import androidx.compose.material3.Button
import androidx.compose.material3.CircularProgressIndicator
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.OutlinedTextField
import androidx.compose.material3.RadioButton
import androidx.compose.material3.Text
import androidx.compose.runtime.Composable
import androidx.compose.runtime.collectAsState
import androidx.compose.runtime.getValue
import androidx.compose.runtime.key
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.setValue
import androidx.compose.ui.Modifier
import androidx.compose.ui.platform.LocalResources
import androidx.compose.ui.res.stringResource
import androidx.compose.ui.semantics.Role
import androidx.compose.ui.text.AnnotatedString
import androidx.compose.ui.text.input.KeyboardType
import androidx.compose.ui.text.input.OffsetMapping
import androidx.compose.ui.text.input.TransformedText
import androidx.compose.ui.text.input.VisualTransformation
import androidx.compose.ui.unit.dp
import androidx.lifecycle.compose.LifecycleStartEffect
import io.github.mrgryzon.nibble.core.ffi.PairingDevice

/**
 * "Enter code": the devices that show one, looked for only while this page is on the screen,
 * and under the chosen row the field for the code. Nothing connects before "Pair".
 */
@Composable
internal fun EnterScreen(
    error: PairingError?,
    chosen: String,
    onChoose: (String) -> Unit,
    address: String,
    onAddress: (String) -> Unit,
) {
    val state by SyncService.state.collectAsState()
    // A node that has just started, or started again, has to be asked anew.
    val up = state is SyncState.Running || state is SyncState.Silent
    LifecycleStartEffect(up) {
        if (up) NodeRunner.browsePairing(true)
        onStopOrDispose { NodeRunner.browsePairing(false) }
    }
    val devices by NodeRunner.found.collectAsState()
    Page(R.string.pair_enter) {
        // Under the field, unless the chosen device is gone and there is none.
        val fieldShown = chosen == BY_ADDRESS || devices.any { it.instance == chosen }
        if (error != null && !fieldShown) Line(stringResource(errorText(error)))
        if (devices.isEmpty()) {
            CircularProgressIndicator()
            Line(stringResource(R.string.enter_empty))
        }
        Group {
            devices.forEach { device ->
                key(device.instance) {
                    DeviceRow(device, device.instance == chosen) { onChoose(device.instance) }
                    if (device.instance == chosen) {
                        CodeEntry(error, addressesOf(chosen, address, devices))
                    }
                    Divide()
                }
            }
            Choice(chosen == BY_ADDRESS, { onChoose(BY_ADDRESS) }) {
                Title(stringResource(R.string.enter_by_address))
            }
            if (chosen == BY_ADDRESS) {
                OutlinedTextField(
                    value = address,
                    onValueChange = onAddress,
                    modifier = Modifier.fillMaxWidth().padding(horizontal = 14.dp),
                    colors = fieldColors(),
                    label = { Text(stringResource(R.string.enter_address_label)) },
                    singleLine = true,
                    keyboardOptions = KeyboardOptions(
                        autoCorrectEnabled = false,
                        keyboardType = KeyboardType.Uri,
                    ),
                )
                CodeEntry(error, addressesOf(chosen, address, devices))
            }
        }
    }
}

@Composable
private fun Choice(selected: Boolean, onChoose: () -> Unit, content: @Composable () -> Unit) {
    Item(
        Modifier.selectable(selected, role = Role.RadioButton, onClick = { if (!selected) onChoose() }),
        leading = { RadioButton(selected, onClick = null) },
    ) { content() }
}

/** The name is a stranger's: plain text, one line. The address tells two of a name apart. */
@Composable
private fun DeviceRow(device: PairingDevice, selected: Boolean, onChoose: () -> Unit) {
    val resources = LocalResources.current
    Choice(selected, onChoose) {
        Title(resources.shownName(device.name, device.kind), maxLines = 1)
        Sub(
            listOfNotNull(resources.shownName("", device.kind), device.addresses.firstOrNull())
                .joinToString(", "),
        )
    }
}

/**
 * The code field and "Pair". The code lives only here, in memory: it is gone with the page, and
 * cleared by the one attempt made with it.
 */
@Composable
private fun CodeEntry(error: PairingError?, addresses: List<String>?) {
    var digits by remember { mutableStateOf("") }
    Column(
        Modifier.padding(horizontal = 14.dp).padding(bottom = 10.dp),
        verticalArrangement = Arrangement.spacedBy(8.dp),
    ) {
        if (error != null) Line(stringResource(errorText(error)))
        OutlinedTextField(
            value = digits,
            onValueChange = { text -> codeInput(text)?.let { digits = it } },
            modifier = Modifier.fillMaxWidth(),
            colors = fieldColors(),
            label = { Text(stringResource(R.string.enter_code_label)) },
            singleLine = true,
            textStyle = MaterialTheme.typography.headlineSmall,
            visualTransformation = CodeGroups,
            // A numeric password keyboard neither suggests nor learns what is typed.
            keyboardOptions = KeyboardOptions(
                autoCorrectEnabled = false,
                keyboardType = KeyboardType.NumberPassword,
            ),
        )
        Button(
            onClick = {
                val code = digits
                digits = ""
                addresses?.let { NodeRunner.pairWithCode(code, it) }
            },
            enabled = codeComplete(digits) && addresses != null,
        ) { Text(stringResource(R.string.action_pair)) }
    }
}

/** Shows the digits in groups of four. */
private val CodeGroups = VisualTransformation { text ->
    TransformedText(
        AnnotatedString(grouped(text.text)),
        object : OffsetMapping {
            override fun originalToTransformed(offset: Int) = if (offset > 4) offset + 1 else offset

            override fun transformedToOriginal(offset: Int) = if (offset > 4) offset - 1 else offset
        },
    )
}

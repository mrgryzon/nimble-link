// SPDX-License-Identifier: GPL-3.0-or-later
package io.github.mrgryzon.nibble

import android.Manifest
import android.content.ActivityNotFoundException
import android.content.Context
import android.content.Intent
import android.os.SystemClock
import android.provider.Settings
import androidx.activity.compose.rememberLauncherForActivityResult
import androidx.activity.result.contract.ActivityResultContracts
import androidx.compose.foundation.selection.selectableGroup
import androidx.compose.material3.Button
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.Text
import androidx.compose.runtime.Composable
import androidx.compose.runtime.collectAsState
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableLongStateOf
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.setValue
import androidx.compose.ui.Modifier
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.platform.LocalResources
import androidx.compose.ui.res.stringResource
import androidx.lifecycle.compose.LifecycleResumeEffect

/** Where the phone takes part, and for "Chosen networks" the list. */
@Composable
internal fun WhereScreen() {
    val context = LocalContext.current
    var where by remember { mutableStateOf(whereToSync(context)) }
    val state by SyncService.state.collectAsState()
    Page(R.string.where) {
        Line(R.string.where_what)
        Text(state.text(LocalResources.current), style = MaterialTheme.typography.titleMedium)
        fun choose(choice: Where) {
            where = choice
            saveWhereToSync(context, choice)
        }
        Group(Modifier.selectableGroup()) {
            Choice(R.string.where_every, R.string.where_every_what, where == Where.EVERY) {
                choose(Where.EVERY)
            }
            Divide()
            Choice(R.string.where_found, R.string.where_found_what, where == Where.FOUND) {
                choose(Where.FOUND)
            }
            Divide()
            Choice(R.string.where_chosen, R.string.where_chosen_what, where == Where.CHOSEN) {
                choose(Where.CHOSEN)
            }
        }
        if (where == Where.CHOSEN) Chosen(state)
    }
}

@Composable
private fun Choice(title: Int, what: Int, selected: Boolean, onSelect: () -> Unit) =
    ChoiceRow(stringResource(title), selected, what = stringResource(what), onSelect = onSelect)

/** What the page shows of the system; read again when the app is resumed or the state changes. */
private data class Access(val precise: Boolean, val background: Boolean, val access: LocationAccess)

private fun access(context: Context) = Access(
    preciseLocationGranted(context),
    backgroundLocationGranted(context),
    locationAccess(context),
)

@Composable
private fun Chosen(state: SyncState) {
    val context = LocalContext.current
    var access by remember(state) { mutableStateOf(access(context)) }
    var chosen by remember { mutableStateOf(chosenNetworks(context)) }
    val current by NodeRunner.networkName.collectAsState()
    fun refresh() {
        access = access(context)
        NodeRunner.whereChanged()
    }
    LifecycleResumeEffect(Unit) {
        access = access(context)
        onPauseOrDispose {}
    }
    fun save(names: Set<String>) {
        chosen = names
        saveChosenNetworks(context, names)
    }

    when (access.access) {
        LocationAccess.NO_PERMISSION -> Permission(access, ::refresh)
        LocationAccess.OFF -> {
            Line(R.string.silent_location_off)
            Button({ openLocationSettings(context) }) {
                Text(stringResource(R.string.action_location_settings))
            }
        }
        LocationAccess.OK -> Unit
    }

    Heading(R.string.where_networks)
    if (chosen.isEmpty()) Line(R.string.where_empty)
    val name = current
    if (chosen.isNotEmpty()) {
        Group {
            chosen.sortedBy(::shownWifiName).forEachIndexed { index, network ->
                // Without the current name, nothing can be said about where the phone is.
                val line = when (name) {
                    null -> R.string.where_listed
                    network -> R.string.where_current_chosen
                    else -> R.string.where_other
                }
                if (index > 0) Divide()
                Network(network, line, R.string.action_remove) { save(chosen - network) }
            }
        }
    }
    if (access.access != LocationAccess.OK) return
    when {
        state == SyncState.Stopped || state is SyncState.Failed -> Line(R.string.where_add_needs_sync)
        state == SyncState.NoWifi -> Line(R.string.where_no_wifi)
        name == null -> Line(R.string.where_unnamed)
        name !in chosen -> Group {
            Network(name, R.string.where_current, R.string.where_add) { save(chosen + name) }
        }
    }
}

@Composable
private fun Network(name: String, line: Int, action: Int, onClick: () -> Unit) = Item(
    leading = { Tile(R.drawable.ic_wifi) },
    trailing = { TextAction(stringResource(action), onClick) },
) {
    Title(shownWifiName(name))
    Sub(stringResource(line))
}

/** A refusal comes back at once when Android no longer asks. */
private const val NOT_ASKED_MS = 400L

/** First the precise location while the app is in use, then, on the system's page, always. */
@Composable
private fun Permission(access: Access, onResult: () -> Unit) {
    val context = LocalContext.current
    var asked by remember { mutableLongStateOf(0L) }
    fun answered(granted: Boolean) {
        // No dialog and no page any more: the app's settings are the way left.
        if (!granted && SystemClock.elapsedRealtime() - asked < NOT_ASKED_MS) openAppSettings(context)
        onResult()
    }
    val precise = rememberLauncherForActivityResult(
        ActivityResultContracts.RequestMultiplePermissions(),
    ) { answered(it[Manifest.permission.ACCESS_FINE_LOCATION] == true) }
    val always = rememberLauncherForActivityResult(ActivityResultContracts.RequestPermission(), ::answered)

    Line(R.string.where_permission_why)
    if (!access.precise) Line(R.string.where_permission_precise)
    if (access.precise && !access.background) Line(R.string.where_permission_always)
    Button(
        {
            asked = SystemClock.elapsedRealtime()
            if (access.precise) {
                always.launch(Manifest.permission.ACCESS_BACKGROUND_LOCATION)
            } else {
                precise.launch(
                    arrayOf(
                        Manifest.permission.ACCESS_COARSE_LOCATION,
                        Manifest.permission.ACCESS_FINE_LOCATION,
                    ),
                )
            }
        },
    ) {
        Text(stringResource(if (access.precise) R.string.action_allow_always else R.string.action_allow))
    }
}

private fun openLocationSettings(context: Context) {
    try {
        context.startActivity(Intent(Settings.ACTION_LOCATION_SOURCE_SETTINGS))
    } catch (_: ActivityNotFoundException) {
        openAppSettings(context)
    }
}

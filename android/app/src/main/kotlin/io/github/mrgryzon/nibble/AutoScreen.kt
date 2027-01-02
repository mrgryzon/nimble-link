// SPDX-License-Identifier: GPL-3.0-or-later
package io.github.mrgryzon.nibble

import android.content.ActivityNotFoundException
import android.content.ClipData
import android.content.ClipboardManager
import android.content.Context
import android.provider.Settings
import androidx.activity.compose.LocalActivity
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.text.selection.SelectionContainer
import androidx.compose.material3.Button
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.Text
import androidx.compose.runtime.Composable
import androidx.compose.runtime.DisposableEffect
import androidx.compose.runtime.collectAsState
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.setValue
import androidx.compose.ui.Modifier
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.res.stringResource
import androidx.compose.ui.text.font.FontFamily
import androidx.compose.ui.unit.dp
import androidx.lifecycle.compose.LifecycleResumeEffect

/** What has to be typed on a PC. */
internal fun adbCommands(packageName: String) = listOf(
    "adb shell pm grant $packageName android.permission.READ_LOGS",
    "adb shell appops set $packageName SYSTEM_ALERT_WINDOW allow",
    "adb shell am force-stop $packageName",
)

/** Apart from the others: "Copy commands" must not take back what it grants. */
internal fun adbRevokeCommand(packageName: String) =
    "adb shell pm revoke $packageName android.permission.READ_LOGS"

internal val AutoState.text: Int
    get() = when (this) {
        AutoState.OFF -> R.string.auto_state_off
        AutoState.SYNC_OFF -> R.string.auto_state_sync_off
        AutoState.NO_PERMISSION -> R.string.auto_state_permission
        AutoState.NEEDS_TEST -> R.string.auto_state_test
        AutoState.PAUSED -> R.string.auto_state_paused
        AutoState.STARTING -> R.string.auto_state_starting
        AutoState.BLIND -> R.string.auto_state_blind
        AutoState.ACTIVE -> R.string.auto_state_active
    }

/** On the main screen, only while it is switched on and does not work. */
@Composable
internal fun AutoPausedLine(onOpen: () -> Unit) {
    val state by AutoMode.state.collectAsState()
    if (!state.needsUser) return
    Column(Modifier.fillMaxWidth().padding(horizontal = 16.dp, vertical = 8.dp)) {
        Text(stringResource(R.string.auto), style = MaterialTheme.typography.titleMedium)
        Text(stringResource(state.text), style = MaterialTheme.typography.bodyMedium)
        TextAction(stringResource(R.string.action_show), onOpen)
    }
}

/** The way to [AutoScreen], with its state. */
@Composable
internal fun AutoRow(onOpen: () -> Unit) {
    val state by AutoMode.state.collectAsState()
    NavRow(R.drawable.ic_clipboard, stringResource(R.string.auto), stringResource(state.text), onClick = onOpen)
}

/** What few people need. */
@Composable
internal fun AdvancedScreen(onAuto: () -> Unit) = Page(R.string.advanced) {
    Group { AutoRow(onAuto) }
    Line(R.string.auto_experimental)
}

/** Automatic sending: what it is, what it needs, and whether it works here. */
@Composable
internal fun AutoScreen() {
    val context = LocalContext.current
    val activity = checkNotNull(LocalActivity.current)
    val state by AutoMode.state.collectAsState()
    val test by AutoMode.test.collectAsState()
    val sync by SyncService.state.collectAsState()
    var readLogs by remember { mutableStateOf(readLogsGranted(context)) }
    var overlay by remember { mutableStateOf(Settings.canDrawOverlays(context)) }
    var wanted by remember { mutableStateOf(autoWanted(context)) }
    val tested = remember(test, state) { autoTested(context) }
    // Coming back from the system's page or from adb.
    LifecycleResumeEffect(Unit) {
        readLogs = readLogsGranted(context)
        overlay = Settings.canDrawOverlays(context)
        AutoMode.update(context)
        onPauseOrDispose {}
    }
    DisposableEffect(Unit) {
        onDispose { if (!activity.isChangingConfigurations) AutoMode.endTest(context) }
    }

    Page(R.string.auto) {
        Line(R.string.auto_experimental)
        Line(R.string.auto_what)
        Line(R.string.auto_passwords)
        Line(R.string.auto_costs)
        Line(R.string.auto_cost_adb)
        Line(R.string.auto_cost_question)
        Line(R.string.auto_cost_message)

        // Off is always possible; on only once it has worked here.
        val allowed = wanted || tested && readLogs && overlay
        Group {
            val words = listOfNotNull(
                stringResource(state.text),
                if (allowed) null else stringResource(R.string.auto_send_needs_test),
            ).joinToString("\n")
            SwitchRow(stringResource(R.string.auto_send), wanted, allowed, what = words) { on ->
                wanted = on
                AutoMode.setEnabled(context, on)
            }
        }
        if (state == AutoState.BLIND) {
            Button({ AutoMode.tryAgain(context) }) { Text(stringResource(R.string.auto_try_again)) }
        }

        if (!readLogs) Line(R.string.auto_missing_logs)
        if (!overlay) {
            Line(R.string.auto_missing_overlay)
            TextAction(stringResource(R.string.auto_overlay_page), { openOverlayPage(context) })
        }
        Button(
            { AutoMode.startTest(context) },
            enabled = readLogs && overlay && sync != SyncState.Stopped && test != TestState.WAITING,
        ) { Text(stringResource(R.string.auto_test)) }
        if (sync == SyncState.Stopped) Line(R.string.auto_state_sync_off)
        when (test) {
            TestState.NONE -> Unit
            TestState.WAITING -> Line(R.string.auto_test_waiting)
            TestState.PASSED -> Line(R.string.auto_test_passed)
            TestState.FAILED -> Line(R.string.auto_test_failed)
        }

        Heading(R.string.auto_commands_title)
        Line(R.string.auto_commands_what)
        val commands = adbCommands(context.packageName)
        Commands(commands)
        TextAction(stringResource(R.string.auto_copy_commands), { copyCommands(context, commands) })
        Line(R.string.auto_revoke_what)
        Commands(listOf(adbRevokeCommand(context.packageName)))
    }
}

@Composable
private fun Commands(commands: List<String>) = Group {
    SelectionContainer {
        Column(Modifier.padding(horizontal = 14.dp, vertical = 10.dp)) {
            commands.forEach {
                Text(
                    it,
                    Modifier.padding(vertical = 4.dp),
                    style = MaterialTheme.typography.bodyMedium.copy(fontFamily = FontFamily.Monospace),
                )
            }
        }
    }
}

private fun copyCommands(context: Context, commands: List<String>) {
    val clip = ClipData.newPlainText("adb", commands.joinToString("\n"))
    context.getSystemService(ClipboardManager::class.java).setPrimaryClip(clip)
}

private fun openOverlayPage(context: Context) {
    try {
        context.startActivity(overlaySettingsIntent(context))
    } catch (_: ActivityNotFoundException) {
        openAppSettings(context)
    }
}

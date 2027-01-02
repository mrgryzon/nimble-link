// SPDX-License-Identifier: GPL-3.0-or-later
package io.github.mrgryzon.nibble

import android.Manifest
import android.content.SharedPreferences
import android.content.pm.PackageManager
import android.os.Build
import android.os.Bundle
import android.view.View
import android.view.WindowManager
import androidx.activity.ComponentActivity
import androidx.activity.compose.BackHandler
import androidx.activity.compose.LocalActivity
import androidx.activity.compose.setContent
import androidx.activity.enableEdgeToEdge
import androidx.activity.viewModels
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.heightIn
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.size
import androidx.compose.foundation.selection.toggleable
import androidx.compose.foundation.shape.RoundedCornerShape
import androidx.compose.material3.Button
import androidx.compose.material3.Card
import androidx.compose.material3.CardDefaults
import androidx.compose.material3.DropdownMenu
import androidx.compose.material3.DropdownMenuItem
import androidx.compose.material3.Icon
import androidx.compose.material3.IconButton
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.Switch
import androidx.compose.material3.Text
import androidx.compose.runtime.Composable
import androidx.compose.runtime.DisposableEffect
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.SideEffect
import androidx.compose.runtime.collectAsState
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.saveable.rememberSaveable
import androidx.compose.runtime.setValue
import androidx.compose.ui.Modifier
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.platform.LocalResources
import androidx.compose.ui.res.painterResource
import androidx.compose.ui.res.pluralStringResource
import androidx.compose.ui.res.stringResource
import androidx.compose.ui.semantics.Role
import androidx.compose.ui.unit.dp
import io.github.mrgryzon.nibble.core.ffi.PeerState
import kotlinx.coroutines.launch

class MainActivity : ComponentActivity() {
    private val browse by viewModels<BrowseModel>()
    private var setup by mutableStateOf(emptyList<SetupItem>())
    private var pairingShown = false

    override fun onCreate(savedInstanceState: Bundle?) {
        enableEdgeToEdge()
        super.onCreate(savedInstanceState)
        // Nothing here is for an autofill service, a typed pairing code least of all.
        window.decorView.importantForAutofill = View.IMPORTANT_FOR_AUTOFILL_NO_EXCLUDE_DESCENDANTS
        setContent {
            NibbleTheme { NibbleApp(setup, ::refreshSetup, browse, ::sendClipboard) { pairingShown = it } }
        }
    }

    override fun onStart() {
        super.onStart()
        Removals.appOpen = true
        Removals.load(this)
        if (syncWanted(this)) SyncService.start(this)
    }

    override fun onStop() {
        // The pairing window is open only while its code is on the screen (rotation aside).
        if (!isChangingConfigurations) NodeRunner.closePairingWindow()
        Removals.appOpen = false
        AutoMode.focus(applicationContext, false)
        super.onStop()
    }

    // Also after the system's dialogs and settings pages, where things change.
    override fun onResume() {
        super.onResume()
        refreshSetup()
        // Location access may have been given or taken meanwhile.
        NodeRunner.whereChanged()
    }

    // Not onResume: the clipboard cannot be looked at before the window has the focus.
    override fun onWindowFocusChanged(hasFocus: Boolean) {
        super.onWindowFocusChanged(hasFocus)
        AutoMode.focus(applicationContext, hasFocus)
        if (!hasFocus) return
        NodeRunner.windowFocused()
        sendNewClip()
    }

    /** What was just copied on this phone, and then the app opened: most likely to be sent. */
    private fun sendNewClip() {
        if (pairingShown) return
        sends.launch {
            val result = NodeRunner.send(applicationContext) { allowed ->
                // Not even read when no device takes it: the system would say it was.
                val content = if (
                    hasWindowFocus() && !pairingShown && sendsByItself(NodeRunner.peers.value)
                ) {
                    ClipboardReader.readIfNew(this@MainActivity, allowed)
                } else {
                    null
                }
                unlessAsked(content)?.asAuto()
            }
            // "No device connected" would be wrong with one connected that is set to "by hand".
            val kept = result == SendResult.Kept &&
                NodeRunner.peers.value.none { it.state == PeerState.CONNECTED }
            if (result is SendResult.Sent || kept || result is SendResult.Silent) {
                result.show(applicationContext)
            }
        }
    }

    /** The "Send clipboard" button: sent by hand, whatever its age. */
    private fun sendClipboard() {
        sends.launch {
            NodeRunner.send(applicationContext) { allowed ->
                unlessAsked(if (hasWindowFocus()) ClipboardReader.read(this@MainActivity, allowed) else null)
            }?.show(applicationContext)
        }
    }

    /** [content], or null for what has to be asked about first: the send window does that. */
    private suspend fun unlessAsked(content: ClipContent?): ClipContent? {
        if (clipNamesToAskAbout(applicationContext, content).isEmpty()) return content
        startActivity(sendClipboardIntent(this))
        return null
    }

    private fun refreshSetup() {
        setup = missingSetup(this)
    }
}

private enum class Screen {
    MAIN, ADD, SCAN, PASTE, ENTER, SHOW, DEVICE, BROWSE, SHARED, FOLDER, DIAGNOSTICS, WHERE, ADVANCED, AUTO,
    ABOUT, LICENCES
}

@Composable
private fun NibbleApp(
    setup: List<SetupItem>,
    onSetupChange: () -> Unit,
    browse: BrowseModel,
    onSend: () -> Unit,
    onPairingShown: (Boolean) -> Unit,
) {
    var screen by rememberSaveable { mutableStateOf(Screen.MAIN) }
    var device by rememberSaveable { mutableStateOf("") }
    // The chosen row of "Enter code" and the address typed there. The code itself is never saved.
    var chosen by rememberSaveable { mutableStateOf("") }
    var address by rememberSaveable { mutableStateOf("") }
    // "Shared folders" was opened from a device's page, and goes back there.
    var fromDevice by rememberSaveable { mutableStateOf(false) }
    // The same for "Automatic sending" and "Advanced".
    var fromAdvanced by rememberSaveable { mutableStateOf(false) }
    val peers by NodeRunner.peers.collectAsState()
    val peer = peers.find { it.id == device }
    val pairing by NodeRunner.pairing.collectAsState()
    val context = LocalContext.current
    // Here, not on the main screen: it must be there when the answer arrives.
    val askCamera = rememberPermissionRequest { screen = Screen.SCAN }
    fun leave() {
        NodeRunner.dismissPairing()
        screen = Screen.MAIN
    }
    // The four ways to pair. "Add device", which leads to them, shows nothing secret.
    val onPairingPage = screen in listOf(Screen.SCAN, Screen.PASTE, Screen.ENTER, Screen.SHOW)
    val pairingShown = onPairingPage || pairing.isResult
    BackHandler(screen != Screen.MAIN || pairing.isResult) {
        when {
            pairing.isResult -> leave()
            onPairingPage -> {
                // What was being done there ends with the page.
                NodeRunner.dismissPairing()
                screen = Screen.ADD
            }
            screen == Screen.SHARED && fromDevice -> screen = Screen.DEVICE
            screen == Screen.AUTO && fromAdvanced -> screen = Screen.ADVANCED
            screen == Screen.LICENCES -> screen = Screen.ABOUT
            else -> leave()
        }
    }
    LaunchedEffect(screen) { if (screen != Screen.BROWSE) browse.leave() }
    SecureWindow(pairingShown)
    SideEffect { onPairingShown(pairingShown) }
    val waiting by NodeRunner.waiting.collectAsState()
    HideFromRecents(screen == Screen.MAIN && waiting.any { it.text != null })
    // The device has gone: so does its page.
    LaunchedEffect(screen, peer == null) {
        if ((screen == Screen.DEVICE || screen == Screen.BROWSE) && peer == null) screen = Screen.MAIN
    }

    when {
        pairing.isResult -> ResultScreen(pairing, screen == Screen.SHOW, ::leave)
        screen == Screen.ADD -> AddScreen(
            onScan = {
                if (cameraGranted(context) ||
                    !context.packageManager.hasSystemFeature(PackageManager.FEATURE_CAMERA_ANY)
                ) {
                    screen = Screen.SCAN
                } else {
                    askCamera(Manifest.permission.CAMERA)
                }
            },
            onEnter = {
                chosen = ""
                address = ""
                screen = Screen.ENTER
            },
            onShow = {
                screen = Screen.SHOW
                NodeRunner.openPairingWindow()
            },
            onPaste = { screen = Screen.PASTE },
        )
        screen == Screen.SCAN -> ScanScreen { screen = Screen.PASTE }
        screen == Screen.PASTE -> PasteScreen()
        screen == Screen.ENTER -> EnterScreen(
            pairing.entryError,
            chosen,
            onChoose = {
                chosen = it
                // What was said is about the last attempt.
                NodeRunner.dismissPairing()
            },
            address,
            onAddress = { address = it },
        )
        screen == Screen.SHOW -> ShowScreen(pairing)
        screen == Screen.DIAGNOSTICS -> DiagnosticsScreen { screen = Screen.WHERE }
        screen == Screen.WHERE -> WhereScreen()
        screen == Screen.ADVANCED -> AdvancedScreen {
            fromAdvanced = true
            screen = Screen.AUTO
        }
        screen == Screen.AUTO -> AutoScreen()
        screen == Screen.ABOUT -> AboutScreen { screen = Screen.LICENCES }
        screen == Screen.LICENCES -> LicencesScreen()
        screen == Screen.FOLDER -> FolderScreen()
        screen == Screen.SHARED -> SharedFoldersScreen()
        screen == Screen.DEVICE && peer != null -> DeviceScreen(
            peer,
            onBrowse = { screen = Screen.BROWSE },
            onShared = {
                fromDevice = true
                screen = Screen.SHARED
            },
        )
        screen == Screen.BROWSE && peer != null -> BrowseScreen(peer, browse) { screen = Screen.DEVICE }
        else -> MainScreen(
            setup,
            onSetupChange,
            onDevice = {
                device = it
                screen = Screen.DEVICE
            },
            onDiagnostics = { screen = Screen.DIAGNOSTICS },
            onWhere = { screen = Screen.WHERE },
            onAuto = {
                fromAdvanced = false
                screen = Screen.AUTO
            },
            onAdvanced = { screen = Screen.ADVANCED },
            onAbout = { screen = Screen.ABOUT },
            onFolder = { screen = Screen.FOLDER },
            onShared = {
                fromDevice = false
                screen = Screen.SHARED
            },
            onAdd = { screen = Screen.ADD },
            onSend = onSend,
        )
    }
}

/** No screenshots, recordings or recents thumbnail while [on] (docs/protocol/02 §2.1). */
@Composable
private fun SecureWindow(on: Boolean) {
    val window = checkNotNull(LocalActivity.current).window
    DisposableEffect(on) {
        if (on) window.addFlags(WindowManager.LayoutParams.FLAG_SECURE)
        onDispose { window.clearFlags(WindowManager.LayoutParams.FLAG_SECURE) }
    }
}

@Composable
private fun MainScreen(
    setup: List<SetupItem>,
    onSetupChange: () -> Unit,
    onDevice: (String) -> Unit,
    onDiagnostics: () -> Unit,
    onWhere: () -> Unit,
    onAuto: () -> Unit,
    onAdvanced: () -> Unit,
    onAbout: () -> Unit,
    onFolder: () -> Unit,
    onShared: () -> Unit,
    onAdd: () -> Unit,
    onSend: () -> Unit,
) {
    Page(
        stringResource(R.string.app_name),
        back = false,
        actions = { Menu(onDiagnostics, onAdvanced, onAbout) },
    ) {
        RemovalLines()
        SyncCard(onWhere, onAuto)
        SendButton(onSend)
        WaitingCards()
        Transfers()
        OutcomeMessage()
        DevicesSection(onDevice, onAdd)
        SetupSection(setup, onSetupChange)
        Settings(onWhere, onFolder, onShared, onAuto)
    }
}

@Composable
private fun Menu(onDiagnostics: () -> Unit, onAdvanced: () -> Unit, onAbout: () -> Unit) {
    var open by remember { mutableStateOf(false) }
    Box {
        IconButton({ open = true }) {
            Icon(painterResource(R.drawable.ic_menu), stringResource(R.string.menu))
        }
        DropdownMenu(open, onDismissRequest = { open = false }) {
            listOf(
                R.string.diagnostics to onDiagnostics,
                R.string.advanced to onAdvanced,
                R.string.about to onAbout,
            ).forEach { (title, go) ->
                DropdownMenuItem(
                    text = { Text(stringResource(title)) },
                    onClick = {
                        open = false
                        go()
                    },
                )
            }
        }
    }
}

/** No picture of the window among the recent apps while it shows another device's text. */
@Composable
private fun HideFromRecents(hide: Boolean) {
    if (Build.VERSION.SDK_INT < Build.VERSION_CODES.TIRAMISU) return
    val activity = checkNotNull(LocalActivity.current)
    SideEffect { activity.setRecentsScreenshotEnabled(!hide) }
}

@Composable
private fun SendButton(onSend: () -> Unit) {
    val peers by NodeRunner.peers.collectAsState()
    val state by SyncService.state.collectAsState()
    if (peers.isEmpty()) return
    Button(
        onSend,
        Modifier.fillMaxWidth().heightIn(min = 48.dp),
        enabled = state is SyncState.Running && canSend(peers),
    ) {
        Icon(painterResource(R.drawable.ic_upload), null, Modifier.padding(end = 8.dp).size(20.dp))
        Text(stringResource(R.string.action_send_clipboard))
    }
}

/** Who has removed this device, each until dismissed. */
@Composable
private fun RemovalLines() {
    val context = LocalContext.current
    val removed by Removals.lines.collectAsState()
    removed.forEach { (id, name) ->
        Group {
            Item(leading = { Tile(R.drawable.ic_warning, Tone.AMBER) }) {
                Text(stringResource(R.string.removed_by, name), style = MaterialTheme.typography.bodyLarge)
                TextAction(stringResource(R.string.action_dismiss), { Removals.dismiss(context, id) })
            }
        }
    }
}

/** The switch, what sync does now as words and as a picture, and what is to be said about it. */
@Composable
private fun SyncCard(onWhere: () -> Unit, onAuto: () -> Unit) {
    val context = LocalContext.current
    // Follows the preference: "Turn off" in the notification changes it too.
    var wanted by remember { mutableStateOf(syncWanted(context)) }
    DisposableEffect(context) {
        val preferences = preferences(context)
        val listener = SharedPreferences.OnSharedPreferenceChangeListener { _, _ ->
            wanted = syncWanted(context)
        }
        preferences.registerOnSharedPreferenceChangeListener(listener)
        onDispose { preferences.unregisterOnSharedPreferenceChangeListener(listener) }
    }
    val state by SyncService.state.collectAsState()
    val colors = MaterialTheme.colorScheme
    Card(
        Modifier.fillMaxWidth(),
        shape = RoundedCornerShape(20.dp),
        colors = CardDefaults.cardColors(
            containerColor = if (state == SyncState.Stopped) colors.surfaceVariant else colors.primaryContainer,
            contentColor = if (state == SyncState.Stopped) colors.onSurface else colors.onPrimaryContainer,
        ),
    ) {
        Item(
            Modifier.toggleable(wanted, role = Role.Switch) { on ->
                saveSyncWanted(context, on)
                if (on) SyncService.start(context) else SyncService.stop(context)
            }.padding(vertical = 6.dp),
            leading = { StatePicture(picture(state)) },
            trailing = { Switch(checked = wanted, onCheckedChange = null) },
        ) {
            Text(stringResource(R.string.sync), style = MaterialTheme.typography.titleLarge)
            Sub(state.text(LocalResources.current))
        }
        if (state is SyncState.Silent) {
            TextAction(stringResource(R.string.action_change_where), onWhere, Modifier.padding(horizontal = 6.dp))
        }
        AutoPausedLine(onAuto)
    }
}

/** The pages of the settings, each with what is set there now. */
@Composable
private fun Settings(onWhere: () -> Unit, onFolder: () -> Unit, onShared: () -> Unit, onAuto: () -> Unit) {
    val context = LocalContext.current
    val folder by NodeRunner.folder.collectAsState()
    val shared by NodeRunner.shared.collectAsState()
    val auto by AutoMode.state.collectAsState()
    Group(Modifier.padding(top = 8.dp)) {
        NavRow(
            R.drawable.ic_wifi,
            stringResource(R.string.where),
            stringResource(
                when (whereToSync(context)) {
                    Where.EVERY -> R.string.where_every
                    Where.FOUND -> R.string.where_found
                    Where.CHOSEN -> R.string.where_chosen
                },
            ),
            onClick = onWhere,
        )
        Divide()
        NavRow(
            R.drawable.ic_download,
            stringResource(R.string.received_files),
            folder?.let { shownFolder(it) },
            onClick = onFolder,
        )
        Divide()
        NavRow(
            R.drawable.ic_folder,
            stringResource(R.string.shared_folders),
            shared?.size?.let {
                if (it == 0) {
                    stringResource(R.string.shared_count_none)
                } else {
                    pluralStringResource(R.plurals.shared_count, it, it)
                }
            },
            onClick = onShared,
        )
        // Experimental: until it is turned on, only under "Advanced".
        if (auto != AutoState.OFF) {
            Divide()
            AutoRow(onAuto)
        }
        Divide()
        var previews by remember { mutableStateOf(previewsWanted(context)) }
        SwitchRow(
            stringResource(R.string.clip_previews),
            previews,
            enabled = true,
            what = stringResource(R.string.clip_previews_what),
        ) {
            previews = it
            savePreviewsWanted(context, it)
        }
    }
}

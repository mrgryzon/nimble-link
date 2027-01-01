// SPDX-License-Identifier: GPL-3.0-or-later
package io.github.mrgryzon.nibble

import android.Manifest
import android.annotation.SuppressLint
import android.app.KeyguardManager
import android.content.ClipboardManager
import android.content.Context
import android.content.Intent
import android.content.pm.PackageManager
import android.net.Uri
import android.os.Build
import android.os.Handler
import android.os.Looper
import android.os.PowerManager
import android.os.SystemClock
import android.provider.Settings
import android.util.Log
import io.github.mrgryzon.nibble.core.ffi.PeerInfo
import io.github.mrgryzon.nibble.core.ffi.SendMode
import kotlinx.coroutines.Job
import kotlinx.coroutines.MainScope
import kotlinx.coroutines.delay
import kotlinx.coroutines.flow.MutableStateFlow
import kotlinx.coroutines.flow.asStateFlow
import kotlinx.coroutines.launch

private const val TAG = "NibbleAuto"
private const val KEY_ENABLED = "auto"

/** The system version ([Build.FINGERPRINT]) the test passed on. */
private const val KEY_TESTED = "auto_tested"

/** How long the user has to answer the system's question. */
private const val PROBE_LIMIT_MS = 60_000L

/** How long the user has to copy something in another app. */
private const val TEST_LIMIT_MS = 60_000L

/** Our own write of a received clip is refused like any other: its line comes at once. */
private const val CANARY_MS = 2_000L
private const val CANARY_MISSES = 2

/** Before Android 13: the first and the longest wait before a dead child is started again. */
private const val RESTART_MS = 2_000L
private const val RESTART_MAX_MS = 300_000L

internal fun autoWanted(context: Context) = preferences(context).getBoolean(KEY_ENABLED, false)

internal fun autoTested(context: Context) =
    preferences(context).getString(KEY_TESTED, null) == Build.FINGERPRINT

internal fun readLogsGranted(context: Context) =
    context.checkSelfPermission(Manifest.permission.READ_LOGS) == PackageManager.PERMISSION_GRANTED

internal enum class TestState { NONE, WAITING, PASSED, FAILED }

/**
 * Automatic sending, experimental (ADR 0006). While it runs, a clipboard listener makes the
 * system write a line each time another app copies; [LogChild] sees it, and [AutoReadActivity]
 * takes the focus for a moment to read the clip.
 *
 * Main thread only. [SyncService] says whether it may run at all.
 */
@SuppressLint("StaticFieldLeak") // Only ever the application context.
internal object AutoMode {
    private val scope = MainScope()
    private val main = Handler(Looper.getMainLooper())
    private var app: Context? = null

    private var serviceUp = false
    private var focused = false
    private var testing = false
    private var watch: LogChild? = null
    private var probe: LogChild? = null
    private var child = Child.NONE

    /** The probe saw nothing while the system's question was up: ask again once it is answered. */
    private var unanswered = false
    private var askedAgain = false
    private var probeLimit: Job? = null
    private var testLimit: Job? = null
    private var canary: Job? = null
    private var canaryMisses = 0
    private var restart: Job? = null
    private val backoff = Backoff(RESTART_MS, RESTART_MAX_MS)
    private var limit = ReadLimit()

    private val mutableState = MutableStateFlow(AutoState.OFF)
    val state = mutableState.asStateFlow()

    private val mutableTest = MutableStateFlow(TestState.NONE)
    val test = mutableTest.asStateFlow()

    // Without a listener the system refuses nothing, and writes nothing.
    private val listener = ClipboardManager.OnPrimaryClipChangedListener {}

    /** For tests. */
    val running: Boolean get() = watch != null

    fun service(context: Context, up: Boolean) {
        serviceUp = up
        update(context)
    }

    /** Whether our window has the focus. */
    fun focus(context: Context, has: Boolean) {
        focused = has
        if (has && unanswered) {
            unanswered = false
            askedAgain = true
            stop()
        }
        update(context)
    }

    @SuppressLint("UseKtx") // As in saveSyncWanted.
    fun setEnabled(context: Context, on: Boolean) {
        preferences(context).edit().putBoolean(KEY_ENABLED, on).apply()
        update(context)
    }

    /** The "Test" button: passes when the next copy in another app is read. */
    fun startTest(context: Context) {
        testing = true
        forgetBlind()
        limit = ReadLimit()
        mutableTest.value = TestState.WAITING
        testLimit?.cancel()
        testLimit = scope.launch {
            delay(TEST_LIMIT_MS)
            testEnded(TestState.FAILED)
        }
        update(context)
    }

    /** The page is gone, and its result with it. */
    fun endTest(context: Context) {
        testing = false
        testLimit?.cancel()
        mutableTest.value = TestState.NONE
        update(context)
    }

    /** The "Try again" button, after the system did not let us see the log. */
    fun tryAgain(context: Context) {
        forgetBlind()
        update(context)
    }

    private fun forgetBlind() {
        if (child != Child.BLIND) return
        child = Child.NONE
        askedAgain = false
    }

    @SuppressLint("UseKtx")
    fun testPassed(context: Context) {
        if (mutableTest.value != TestState.WAITING) return
        preferences(context).edit().putString(KEY_TESTED, Build.FINGERPRINT).apply()
        testEnded(TestState.PASSED)
        update(context)
    }

    private fun testEnded(result: TestState) {
        if (mutableTest.value != TestState.WAITING) return
        testLimit?.cancel()
        mutableTest.value = result
    }

    /** A received clip has just been written: a session that works shows a line for it. */
    fun ownWrite() {
        val context = app ?: return
        if (child != Child.READY || focused || !screenUsable(context)) return
        canary?.cancel()
        canary = scope.launch {
            delay(CANARY_MS)
            canary = null
            if (++canaryMisses < CANARY_MISSES) return@launch
            Log.w(TAG, "the log shows nothing any more")
            lost()
        }
    }

    private fun inputs(context: Context) = AutoInputs(
        enabled = autoWanted(context),
        tested = autoTested(context),
        testing = testing,
        syncOn = serviceUp,
        readLogs = readLogsGranted(context),
        overlay = Settings.canDrawOverlays(context),
    )

    private fun publish(context: Context) {
        mutableState.value = autoState(inputs(context), child)
    }

    /** Starts or stops the child as things are now. */
    fun update(context: Context) {
        app = context.applicationContext
        if (!wantsChild(inputs(context))) {
            stop()
            askedAgain = false
        } else if (child == Child.NONE && restart == null && maySpawn(Build.VERSION.SDK_INT, focused)) {
            start(context.applicationContext)
        }
        publish(context)
    }

    private fun start(context: Context) {
        context.getSystemService(ClipboardManager::class.java).addPrimaryClipChangedListener(listener)
        child = Child.STARTING
        canaryMisses = 0
        var started: LogChild? = null
        started = LogChild(
            WATCH_COMMAND,
            line = { line ->
                if (isDenial(line, context.packageName)) main.post { if (watch === started) denied(context) }
            },
            ended = {
                main.post {
                    if (watch === started) {
                        Log.w(TAG, "logcat has ended")
                        lost()
                    }
                }
            },
        )
        watch = started
        // A child that may not see the log stays alive and says nothing, so ask.
        var seen = false
        var asked: LogChild? = null
        asked = LogChild(
            PROBE_COMMAND,
            line = {
                if (!seen && !it.startsWith("-----")) {
                    seen = true
                    main.post { if (probe === asked) probed(context, true) }
                }
            },
            ended = { main.post { if (probe === asked) probed(context, false) } },
        )
        probe = asked
        probeLimit = scope.launch {
            delay(PROBE_LIMIT_MS)
            probed(context, false)
        }
    }

    private fun probed(context: Context, sees: Boolean) {
        endProbe()
        if (sees) {
            child = Child.READY
            askedAgain = false
            backoff.reset()
        } else if (Build.VERSION.SDK_INT >= 33 && !focused && !askedAgain) {
            // The system gives a reader that only dumps a few seconds, the user may need longer.
            stop()
            child = Child.STARTING
            unanswered = true
        } else {
            Log.w(TAG, "cannot see the log")
            stop()
            child = Child.BLIND
            askedAgain = false
            testEnded(TestState.FAILED)
        }
        publish(context)
    }

    private fun endProbe() {
        probeLimit?.cancel()
        val asked = probe
        probe = null
        asked?.stop()
    }

    /** The child is gone or says nothing: start again where that needs no question. */
    private fun lost() {
        val context = app ?: return
        stop()
        testEnded(TestState.FAILED)
        if (Build.VERSION.SDK_INT < 33) {
            restart = scope.launch {
                delay(backoff.next())
                restart = null
                update(context)
            }
        }
        // Not update(): with the window focused it would start at once, again and again.
        publish(context)
    }

    private fun stop() {
        endProbe()
        canary?.cancel()
        canary = null
        restart?.cancel()
        restart = null
        unanswered = false
        watch?.let {
            watch = null
            it.stop()
            app?.getSystemService(ClipboardManager::class.java)?.removePrimaryClipChangedListener(listener)
        }
        child = Child.NONE
    }

    private fun screenUsable(context: Context) =
        context.getSystemService(PowerManager::class.java).isInteractive &&
            !context.getSystemService(KeyguardManager::class.java).isKeyguardLocked

    /** The system has refused us the clipboard: something was copied. */
    private fun denied(context: Context) {
        canaryMisses = 0
        val own = canary
        if (own != null) {
            own.cancel()
            canary = null
            // The other lines of our own write must not count as a copy.
            limit.accept(SystemClock.elapsedRealtime())
            return
        }
        if (!screenUsable(context) || !Settings.canDrawOverlays(context)) return
        val test = mutableTest.value == TestState.WAITING
        // No window for a clip that nobody would get.
        val wanted = autoWanted(context) && autoTested(context) && mayReach(NodeRunner.peers.value)
        if (!test && !wanted) return
        if (!limit.accept(SystemClock.elapsedRealtime())) return
        context.startActivity(autoReadIntent(context, test))
    }

    /** Also while silent: the clip is kept for the next connection. */
    private fun mayReach(peers: List<PeerInfo>) = SyncService.state.value.let {
        (it is SyncState.Running || it is SyncState.Silent) && peers.any { peer -> peer.grants.send == SendMode.AUTO }
    }

    /** For tests: as if the system had killed it. */
    fun killChild() {
        watch?.stop()
    }
}

/** The system's page for "display over other apps". */
internal fun overlaySettingsIntent(context: Context) = Intent(
    Settings.ACTION_MANAGE_OVERLAY_PERMISSION,
    Uri.fromParts("package", context.packageName, null),
)

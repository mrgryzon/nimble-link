// SPDX-License-Identifier: GPL-3.0-or-later
package io.github.mrgryzon.nibble

import android.annotation.SuppressLint
import android.app.KeyguardManager
import android.app.Notification
import android.app.NotificationChannel
import android.app.NotificationManager
import android.app.PendingIntent
import android.app.Service
import android.content.ClipData
import android.content.Context
import android.content.Intent
import android.content.pm.ServiceInfo
import android.graphics.drawable.Icon
import android.net.Uri
import android.os.Build
import android.os.IBinder
import android.os.PowerManager
import android.os.SystemClock
import android.util.Log
import io.github.mrgryzon.nibble.core.ffi.FilePhase
import io.github.mrgryzon.nibble.core.ffi.PeerState
import kotlinx.coroutines.MainScope
import kotlinx.coroutines.cancel
import kotlinx.coroutines.delay
import kotlinx.coroutines.flow.StateFlow
import kotlinx.coroutines.flow.combine
import kotlinx.coroutines.flow.conflate
import kotlinx.coroutines.launch

private const val TAG = "NibbleSync"
private const val CHANNEL = "sync"
private const val NOTIFICATION = 1
private const val ACTION_STOP = "io.github.mrgryzon.nibble.STOP"
private const val ACTION_TURN_OFF = "io.github.mrgryzon.nibble.TURN_OFF"
private const val ACTION_SEND_FILES = "io.github.mrgryzon.nibble.SEND_FILES"
/** Between two updates of the notification. */
private const val UPDATE_MS = 400L
private const val EXTRA_DEVICE = "device"
/** What a button or a send asks for: none of these turns sync on. */
private val BUTTON_ACTIONS = setOf(
    ACTION_SEND_FILES,
    FileNotices.ACTION_ACCEPT,
    FileNotices.ACTION_DECLINE,
    FileNotices.ACTION_CANCEL,
    ClipNotices.ACTION_DISCARD,
)

/** Longer than any transfer that goes on takes for [AWAKE_BYTES]: 17 kB a second is enough. */
private const val AWAKE_MS = 60_000L

/**
 * The foreground service that keeps the process, and with it the node ([NodeRunner]), alive.
 *
 * Starts and stops both go through [onStartCommand], so they arrive in the order they were
 * asked for. `stopService` would crash the app if a start were still on its way.
 *
 * It stays in the foreground while [SyncState.Failed]: its notification is where a user who has
 * not opened the app (after a boot) learns that nothing syncs. Opening the app retries.
 */
class SyncService : Service() {
    private val scope = MainScope()
    private var foreground = false

    override fun onCreate() {
        super.onCreate()
        ImageFiles.of(this).cleanAtStart()
        keepAwakeWhileTransferring()
        val channel = NotificationChannel(
            CHANNEL,
            getString(R.string.channel_sync),
            NotificationManager.IMPORTANCE_LOW,
        )
        notifications().createNotificationChannel(channel)
        scope.launch {
            // Connecting changes it a few times at once. Newer Android drops updates that come too
            // quickly, the last one too, so they are spaced and only the latest counts.
            state.combine(AutoMode.state) { sync, _ -> sync }.conflate().collect {
                if (!foreground) return@collect
                update(it)
                delay(UPDATE_MS)
            }
        }
    }

    override fun onStartCommand(intent: Intent?, flags: Int, startId: Int): Int {
        // First: the system kills an app that is late with this.
        try {
            startForeground(
                NOTIFICATION,
                notification(state.value),
                ServiceInfo.FOREGROUND_SERVICE_TYPE_CONNECTED_DEVICE,
            )
        } catch (e: IllegalStateException) {
            return refused(e)
        } catch (e: SecurityException) {
            return refused(e)
        }
        foreground = true
        if (intent?.action == ACTION_TURN_OFF) saveSyncWanted(this, false)
        // A button or a send that arrives when sync is off must not turn it on.
        val button = intent?.takeIf { it.action in BUTTON_ACTIONS }
        val stop = intent?.action == ACTION_STOP || intent?.action == ACTION_TURN_OFF ||
            (button != null && !syncWanted(this))
        NodeRunner.request(this, on = !stop)
        AutoMode.service(this, !stop)
        commands++
        if (!stop) {
            button?.let(::button)
            return START_STICKY
        }
        // Still said: the notification may be left from a process that has ended.
        button?.takeIf { it.action == ClipNotices.ACTION_DISCARD }?.let(::button)
        leaveForeground()
        // Keeps the service if a newer start is already on its way.
        stopSelf(startId)
        return START_NOT_STICKY
    }

    private fun button(intent: Intent) {
        if (intent.action == ClipNotices.ACTION_DISCARD) {
            val id = clipId(intent) ?: return
            if (!NodeRunner.discardClip(id)) clipGone(applicationContext, id)
            return
        }
        if (intent.action == ACTION_SEND_FILES) {
            val device = intent.getStringExtra(EXTRA_DEVICE) ?: return
            // The grant that came with this start lasts until the service stops.
            val uris = intent.clipData?.let { clip ->
                (0 until clip.itemCount).mapNotNull { clip.getItemAt(it).uri }
            }.orEmpty()
            sends.launch {
                NodeRunner.sendFiles(applicationContext, device, uris).show(applicationContext)
            }
            return
        }
        val id = FileNotices.transfer(intent) ?: return
        when (intent.action) {
            FileNotices.ACTION_ACCEPT -> {
                val locked = getSystemService(KeyguardManager::class.java).isDeviceLocked
                // Else the question stays, for when the phone is unlocked.
                if (mayAccept(Build.VERSION.SDK_INT, locked)) NodeRunner.answerFiles(id, true)
            }
            FileNotices.ACTION_DECLINE -> NodeRunner.answerFiles(id, false)
            FileNotices.ACTION_CANCEL -> NodeRunner.cancelFiles(id)
        }
    }

    /**
     * The foreground type `connectedDevice` has no time limit, but it does not keep the
     * processor awake: with the screen off a transfer would crawl or stall.
     */
    private fun keepAwakeWhileTransferring() {
        val lock = getSystemService(PowerManager::class.java)
            .newWakeLock(PowerManager.PARTIAL_WAKE_LOCK, "NibbleLink:files")
        lock.setReferenceCounted(false)
        val rule = AwakeRule()
        scope.launch {
            try {
                NodeRunner.transfers.collect { list ->
                    val connected = NodeRunner.peers.value
                        .filter { it.state == PeerState.CONNECTED }
                        .map { it.id }
                    val running = list
                        .filter { it.phase == FilePhase.Running && it.peer in connected }
                        .associate { it.id to it.doneBytes }
                    // A stalled or trickling transfer lets go: the lock runs out.
                    when (rule.step(running, SystemClock.elapsedRealtime())) {
                        Awake.RENEW -> lock.acquire(AWAKE_MS)
                        Awake.RELEASE -> if (lock.isHeld) lock.release()
                        Awake.LEAVE -> Unit
                    }
                }
            } finally {
                if (lock.isHeld) lock.release()
            }
        }
    }

    override fun onTimeout(startId: Int, fgsType: Int) {
        // connectedDevice has no time limit today.
        NodeRunner.request(this, on = false)
        AutoMode.service(this, false)
        leaveForeground()
        stopSelf()
    }

    override fun onDestroy() {
        foreground = false
        scope.cancel()
        NodeRunner.request(this, on = false)
        AutoMode.service(this, false)
        super.onDestroy()
    }

    override fun onBind(intent: Intent?): IBinder? = null

    private fun refused(e: Exception): Int {
        Log.w(TAG, "not allowed in the foreground: $e")
        stopSelf()
        return START_NOT_STICKY
    }

    private fun leaveForeground() {
        foreground = false
        stopForeground(STOP_FOREGROUND_REMOVE)
    }

    private fun notifications() = getSystemService(NotificationManager::class.java)

    // Without POST_NOTIFICATIONS the system drops it.
    @SuppressLint("MissingPermission", "NotificationPermission")
    private fun update(state: SyncState) = notifications().notify(NOTIFICATION, notification(state))

    private fun notification(state: SyncState): Notification {
        val open = PendingIntent.getActivity(
            this,
            0,
            Intent(this, MainActivity::class.java).addFlags(Intent.FLAG_ACTIVITY_SINGLE_TOP),
            PendingIntent.FLAG_IMMUTABLE,
        )
        val turnOff = PendingIntent.getService(
            this,
            0,
            Intent(this, SyncService::class.java).setAction(ACTION_TURN_OFF),
            PendingIntent.FLAG_IMMUTABLE,
        )
        val send = Notification.Action.Builder(
            Icon.createWithResource(this, R.drawable.ic_sync),
            getString(R.string.action_send_clipboard),
            PendingIntent.getActivity(
                this,
                0,
                sendClipboardIntent(this),
                PendingIntent.FLAG_IMMUTABLE,
            ),
        )
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.S) send.setAuthenticationRequired(true)
        // Stopped here only means that the request has not been handled yet.
        val shown = if (state == SyncState.Stopped) SyncState.Starting else state
        // Only if nothing worse is to be said about sync itself.
        val paused = shown is SyncState.Running && !shown.blocked && AutoMode.state.value.needsUser
        val builder = Notification.Builder(this, CHANNEL)
            .setSmallIcon(R.drawable.ic_sync)
            .setContentTitle(getString(R.string.app_name))
            .setContentText(if (paused) getString(R.string.auto_paused) else shown.text(resources))
            .setContentIntent(open)
            .setOngoing(true)
            .setOnlyAlertOnce(true)
            .addAction(send.build())
            .addAction(
                Notification.Action.Builder(
                    Icon.createWithResource(this, R.drawable.ic_sync),
                    getString(R.string.action_turn_off),
                    turnOff,
                ).build(),
            )
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.S) {
            builder.setForegroundServiceBehavior(Notification.FOREGROUND_SERVICE_IMMEDIATE)
        }
        return builder.build()
    }

    companion object {
        val state: StateFlow<SyncState> get() = NodeRunner.state

        /** For tests: how many starts and stops have arrived. */
        internal var commands = 0
            private set

        /** Also retries after a failure. */
        fun start(context: Context) {
            try {
                context.startForegroundService(Intent(context, SyncService::class.java))
            } catch (e: IllegalStateException) {
                // ForegroundServiceStartNotAllowedException: the next app open starts it.
                Log.w(TAG, "cannot start from the background: $e")
            } catch (e: SecurityException) {
                Log.w(TAG, "cannot start: $e")
            }
        }

        /**
         * Sends files to one device. The caller's permission to read [uris] is handed to the
         * service, which keeps it while it runs.
         */
        fun sendFiles(context: Context, deviceId: String, uris: List<Uri>) {
            val clip = ClipData(null, arrayOf("*/*"), ClipData.Item(uris.first()))
            uris.drop(1).forEach { clip.addItem(ClipData.Item(it)) }
            val intent = Intent(context, SyncService::class.java)
                .setAction(ACTION_SEND_FILES)
                .putExtra(EXTRA_DEVICE, deviceId)
                .addFlags(Intent.FLAG_GRANT_READ_URI_PERMISSION)
            intent.clipData = clip
            try {
                context.startForegroundService(intent)
            } catch (e: IllegalStateException) {
                Log.w(TAG, "cannot start from the background: ${e.javaClass.simpleName}")
            } catch (e: SecurityException) {
                // No right to hand on a URI. The message would name it.
                Log.w(TAG, "cannot send: ${e.javaClass.simpleName}")
            }
        }

        fun stop(context: Context) {
            try {
                context.startService(Intent(context, SyncService::class.java).setAction(ACTION_STOP))
            } catch (e: IllegalStateException) {
                // Only in the background, where no service of ours is running.
                Log.w(TAG, "nothing to stop: $e")
            }
        }
    }
}

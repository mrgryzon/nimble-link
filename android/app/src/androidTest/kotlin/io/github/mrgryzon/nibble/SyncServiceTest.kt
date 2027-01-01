// SPDX-License-Identifier: GPL-3.0-or-later
package io.github.mrgryzon.nibble

import android.app.ActivityManager
import android.content.Context
import android.content.ContextWrapper
import android.content.Intent
import android.os.ParcelFileDescriptor
import android.provider.Settings
import androidx.test.platform.app.InstrumentationRegistry
import io.github.mrgryzon.nibble.core.NibbleNode
import io.github.mrgryzon.nibble.core.ffi.CoreStatus
import java.io.File
import kotlin.time.Duration.Companion.seconds
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.delay
import kotlinx.coroutines.runBlocking
import kotlinx.coroutines.withContext
import kotlinx.coroutines.withTimeout
import org.junit.After
import org.junit.Assert.assertArrayEquals
import org.junit.Assert.assertEquals
import org.junit.Assert.assertNull
import org.junit.Assert.assertSame
import org.junit.Assert.assertTrue
import org.junit.Before
import org.junit.Test

internal val instrumentation = InstrumentationRegistry.getInstrumentation()
internal val context: Context = instrumentation.targetContext

/** Waits for a condition that is evaluated on the main thread. */
internal suspend fun await(what: String, condition: () -> Boolean) {
    try {
        withTimeout(20.seconds) {
            while (!withContext(Dispatchers.Main) { condition() }) delay(20)
        }
    } catch (e: kotlinx.coroutines.TimeoutCancellationException) {
        throw AssertionError("timed out waiting for $what, state ${SyncService.state.value}", e)
    }
}

@Suppress("DEPRECATION") // Still lists the services of one's own app.
private fun service() = context.getSystemService(ActivityManager::class.java)
    .getRunningServices(Int.MAX_VALUE)
    .find { it.service.className == SyncService::class.java.name }

/** Makes the requests, then waits until all have arrived and the last one has been dealt with. */
internal suspend fun request(vararg on: Boolean) {
    val before = withContext(Dispatchers.Main) {
        val before = SyncService.commands
        on.forEach { if (it) SyncService.start(context) else SyncService.stop(context) }
        before
    }
    await("the requests") { SyncService.commands >= before + on.size && NodeRunner.idle }
}

private suspend fun node(): NibbleNode =
    checkNotNull(withContext(Dispatchers.Main) { NodeRunner.node }) { "no node" }

internal suspend fun assertRunning(): NibbleNode {
    await("running") { NodeRunner.idle && SyncService.state.value is SyncState.Running }
    val node = node()
    assertTrue(node.status.value is CoreStatus.Started)
    assertTrue(node.isRunning())
    assertEquals(true, service()?.foreground)
    return node
}

internal suspend fun assertStopped() {
    await("stopped") {
        NodeRunner.idle && SyncService.state.value == SyncState.Stopped && service() == null
    }
    assertNull(withContext(Dispatchers.Main) { NodeRunner.node })
}

internal fun shell(command: String): String =
    ParcelFileDescriptor.AutoCloseInputStream(
        instrumentation.uiAutomation.executeShellCommand(command),
    ).use { it.readBytes().decodeToString() }

class SyncServiceTest {
    private var wanted = true

    @Before
    fun setUp() = runBlocking {
        wanted = syncWanted(context)
        assertStopped()
    }

    @After
    fun tearDown() = runBlocking {
        saveSyncWanted(context, wanted)
        request(false)
        assertStopped()
    }

    @Test
    fun startsAndStops() = runBlocking {
        request(true)
        assertRunning()
        request(false)
        assertStopped()
    }

    @Test
    fun startTwiceKeepsOneNode() = runBlocking {
        request(true)
        val first = assertRunning()
        request(true)
        assertSame(first, assertRunning())
    }

    @Test
    fun theLastRequestWins() = runBlocking {
        request(true, false, true, false, true)
        assertRunning()
        request(false, true, false)
        assertStopped()
        request(true)
        assertRunning()
        request(false, true)
        assertRunning()
        Unit
    }

    @Test
    fun stopDuringCreation() = runBlocking {
        withContext(Dispatchers.Main) { SyncService.start(context) }
        await("starting") { SyncService.state.value != SyncState.Stopped }
        request(false)
        assertStopped()
    }

    @Test
    fun startDuringClose() = runBlocking {
        request(true)
        val first = assertRunning()
        val before = SyncService.commands
        withContext(Dispatchers.Main) { SyncService.stop(context) }
        await("the stop") { SyncService.commands > before }
        request(true)
        assertTrue(first !== assertRunning())
    }

    @Test
    fun aNewServiceInstanceStartsAgain() = runBlocking {
        request(true)
        assertRunning()
        // Destroyed from outside, and created again at once. The node may survive that: when
        // both requests are there before the runner looks, it skips the first.
        context.stopService(Intent(context, SyncService::class.java))
        request(true)
        assertRunning()
        Unit
    }

    @Test
    fun identitySurvivesARestart() = runBlocking {
        request(true)
        val id = assertRunning().identity().deviceId
        request(false)
        assertStopped()
        request(true)
        assertEquals(id, assertRunning().identity().deviceId)
    }

    @Test
    fun unreadableSecretFailsAndKeepsTheFile() = runBlocking {
        request(true)
        val id = assertRunning().identity().deviceId
        request(false)
        assertStopped()

        val files = File(context.noBackupFilesDir, "secrets").listFiles().orEmpty()
        assertTrue(files.isNotEmpty())
        val good = files.associateWith { it.readBytes() }
        val bad = byteArrayOf(9, 9, 9)
        try {
            files.forEach { it.writeBytes(bad) }
            request(true)
            val failed = SyncState.Failed(Failure.IDENTITY)
            assertEquals(failed, SyncService.state.value)
            assertNull(withContext(Dispatchers.Main) { NodeRunner.node })
            assertEquals(true, service()?.foreground)
            request(true)
            assertEquals(failed, SyncService.state.value)
            files.forEach { assertArrayEquals(bad, it.readBytes()) }
        } finally {
            good.forEach { (file, bytes) -> file.writeBytes(bytes) }
        }
        request(true)
        assertEquals(id, assertRunning().identity().deviceId)
    }

    @Test
    fun bootReceiverFollowsThePreference() = runBlocking {
        val boot = Intent(Intent.ACTION_BOOT_COMPLETED)
        val before = SyncService.commands

        saveSyncWanted(context, false)
        withContext(Dispatchers.Main) { BootReceiver().onReceive(context, boot) }
        saveSyncWanted(context, true)
        withContext(Dispatchers.Main) {
            BootReceiver().onReceive(context, Intent(Intent.ACTION_SCREEN_ON))
        }
        // Neither asked for anything, so only this start arrives.
        request(true)
        assertEquals(before + 1, SyncService.commands)
        request(false)
        assertStopped()

        for (action in listOf(Intent.ACTION_BOOT_COMPLETED, Intent.ACTION_MY_PACKAGE_REPLACED)) {
            withContext(Dispatchers.Main) { BootReceiver().onReceive(context, Intent(action)) }
            assertRunning()
            request(false)
            assertStopped()
        }
    }

    /** Whatever the permission state is: revoking one would kill the process. */
    @Test
    fun runningSaysWhetherTheLocalNetworkIsBlocked() = runBlocking {
        request(true)
        assertRunning()
        val state = SyncService.state.value as SyncState.Running
        assertEquals(localNetworkBlocked(context), state.blocked)
        assertEquals(state.blocked, SetupItem.LOCAL_NETWORK in missingSetup(context))
    }

    /** The emulator has no MIUI, so this takes the fallback. */
    @Test
    fun autostartFallsBackToTheAppSettings() {
        val started = mutableListOf<Intent>()
        val recording = object : ContextWrapper(context) {
            override fun startActivity(intent: Intent) {
                super.startActivity(intent.addFlags(Intent.FLAG_ACTIVITY_NEW_TASK))
                started += intent
            }
        }
        try {
            openAutostart(recording)
            assertEquals(
                listOf(Settings.ACTION_APPLICATION_DETAILS_SETTINGS),
                started.map { it.action },
            )
        } finally {
            shell("input keyevent KEYCODE_HOME")
        }
    }

    @Test
    fun keepAliveFollowsTheScreen() {
        assertEquals(25u, keepAliveSeconds(screenOn = true))
        assertEquals(240u, keepAliveSeconds(screenOn = false))
    }

    /** On the emulator, with wlan0 (Wi-Fi) and eth0 (mobile data). */
    @Test
    fun onlyWifiAddressesAreLocal() = runBlocking {
        val wifi = WifiInterfaces(context)
        var changes = 0
        fun names() = wifi.localInterfaces().map { it.name }.toSet()
        withContext(Dispatchers.Main) {
            wifi.onChange = { changes++ }
            wifi.register()
        }
        try {
            await("Wi-Fi addresses") { wifi.localInterfaces().any { '.' in it.ip } }
            assertTrue(names().toString(), names().all { it.startsWith("wlan") })
            assertTrue(wifi.localInterfaces().none { '%' in it.ip })
            val before = changes
            shell("cmd wifi set-wifi-enabled disabled")
            await("no addresses") { wifi.localInterfaces().isEmpty() }
            assertTrue(changes > before)
        } finally {
            shell("cmd wifi set-wifi-enabled enabled")
            await("Wi-Fi back") { wifi.localInterfaces().any { '.' in it.ip } }
            withContext(Dispatchers.Main) { wifi.unregister() }
        }
    }
}

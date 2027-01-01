// SPDX-License-Identifier: GPL-3.0-or-later
package io.github.mrgryzon.nibble.core

import android.os.Build
import android.security.keystore.KeyInfo
import android.security.keystore.KeyProperties
import android.util.Log
import androidx.test.platform.app.InstrumentationRegistry
import io.github.mrgryzon.nibble.core.ffi.DeviceKind
import io.github.mrgryzon.nibble.core.ffi.FfiException
import io.github.mrgryzon.nibble.core.ffi.LogLevel
import io.github.mrgryzon.nibble.core.ffi.NibbleConfig
import java.io.File
import java.security.InvalidAlgorithmParameterException
import java.security.KeyStore
import java.util.concurrent.Callable
import java.util.concurrent.CyclicBarrier
import java.util.concurrent.Executors
import java.util.concurrent.TimeUnit
import javax.crypto.Cipher
import javax.crypto.SecretKey
import javax.crypto.SecretKeyFactory
import javax.crypto.spec.GCMParameterSpec
import kotlinx.coroutines.runBlocking
import org.junit.After
import org.junit.Assert.assertArrayEquals
import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertNotNull
import org.junit.Assert.assertNull
import org.junit.Assert.assertThrows
import org.junit.Assert.assertTrue
import org.junit.Before
import org.junit.Rule
import org.junit.Test
import org.junit.rules.TemporaryFolder

private const val ALIAS = "nibble.test.secrets"
private const val DIRECTORY = "test-secrets"
private const val MAX_SECRET = 64 * 1024

class KeystoreSecretStoreTest {
    @get:Rule
    val tmp = TemporaryFolder()

    private val context = InstrumentationRegistry.getInstrumentation().targetContext
    private val dir = File(context.noBackupFilesDir, DIRECTORY)
    private val keystore = KeyStore.getInstance("AndroidKeyStore").apply { load(null) }
    private val secret = "hunter2 hunter2 hunter2 hunter2!".toByteArray()

    private fun newStore(strongBox: Boolean = false) =
        KeystoreSecretStore(context, ALIAS, DIRECTORY) { strongBox }

    private val store = newStore()

    @Before
    @After
    fun cleanUp() {
        dir.deleteRecursively()
        keystore.deleteEntry(ALIAS)
    }

    private fun file(name: String) = File(dir, name)

    private fun files(): Map<String, List<Byte>> =
        dir.listFiles().orEmpty().associate { it.name to it.readBytes().toList() }

    private fun assertFails(block: () -> Unit) {
        val error = assertThrows(SecretStoreException::class.java) { block() }
        assertFalse("$error", generateSequence<Throwable>(error) { it.cause }.any { "hunter2" in "$it" })
    }

    @Test
    fun roundTripOverwriteAndDelete() {
        assertNull(store.load("identity"))
        store.delete("identity")
        store.store("identity", secret)
        assertArrayEquals(secret, store.load("identity"))
        assertNull(store.load("other"))
        store.store("identity", byteArrayOf(1))
        assertArrayEquals(byteArrayOf(1), store.load("identity"))
        for (size in listOf(0, MAX_SECRET)) {
            store.store("sized", ByteArray(size) { 7 })
            assertArrayEquals(ByteArray(size) { 7 }, store.load("sized"))
        }
        assertFails { store.store("sized", ByteArray(MAX_SECRET + 1)) }
        assertEquals(MAX_SECRET, store.load("sized")?.size)
        store.delete("identity")
        store.delete("identity")
        assertNull(store.load("identity"))
        assertEquals(setOf("sized"), files().keys)
    }

    @Test
    fun constructionAndMissingSecretsTouchNothing() {
        KeystoreSecretStore(context)
        assertNull(newStore().load("identity"))
        assertFalse(dir.exists())
        assertFalse(keystore.containsAlias(ALIAS))
    }

    @Test
    fun survivesANewInstanceAndLeavesTheCallersArrayAlone() {
        val value = secret.copyOf()
        store.store("identity", value)
        assertArrayEquals(secret, value)
        assertArrayEquals(secret, newStore().load("identity"))
    }

    @Test
    fun fileIsEncryptedPrivateAndOutsideBackups() {
        store.store("identity", secret)
        val first = file("identity").readBytes()
        assertFalse("hunter2" in String(first, Charsets.ISO_8859_1))
        assertEquals(1 + 12 + secret.size + 16, first.size)
        store.store("identity", secret)
        val second = file("identity").readBytes()
        assertFalse(first.copyOfRange(1, 13).contentEquals(second.copyOfRange(1, 13)))
        assertFalse(first.drop(13) == second.drop(13))
        assertEquals(context.noBackupFilesDir, dir.parentFile)
        assertEquals("700", mode(dir))
        assertEquals("600", mode(file("identity")))
    }

    private fun mode(file: File) = (android.system.Os.stat(file.path).st_mode and 0x1ff).toString(8)

    @Test
    fun damagedFilesFailAndAreKept() {
        store.store("identity", secret)
        val good = file("identity").readBytes()
        val tampered = listOf(0, 1, 12, 13, good.size - 17, good.size - 16, good.size - 1).map { at ->
            good.copyOf().also { it[at] = (it[at].toInt() xor 1).toByte() }
        }
        val truncated = good.indices.map { good.copyOf(it) }
        val oversized = listOf(good + 0, ByteArray(MAX_SECRET + 30) { 1 }, good + ByteArray(1 shl 20))
        for (bad in tampered + truncated + oversized) {
            file("identity").writeBytes(bad)
            assertFails { store.load("identity") }
            assertArrayEquals(bad, file("identity").readBytes())
        }
        file("identity").writeBytes(good)
        assertArrayEquals(secret, store.load("identity"))

        file("directory").mkdir()
        assertFails { store.load("directory") }
    }

    @Test
    fun swappedOrRenamedFilesFail() {
        store.store("a", secret)
        store.store("b", byteArrayOf(1))
        val a = file("a").readBytes()
        file("b").copyTo(file("a"), overwrite = true)
        file("b").writeBytes(a)
        file("c").writeBytes(a)
        for (name in listOf("a", "b", "c")) assertFails { store.load(name) }
    }

    @Test
    fun aLostKeyIsNeverReplacedWhileThereAreFiles() {
        store.store("identity", secret)
        val before = files()
        keystore.deleteEntry(ALIAS)
        for (s in listOf(store, newStore())) {
            assertFails { s.load("identity") }
            assertFails { s.store("identity", secret) }
            assertFails { s.store("other", secret) }
        }
        assertFalse(keystore.containsAlias(ALIAS))
        assertEquals(before, files())
        // Another key under the alias does not help either.
        dir.renameTo(File(tmp.root, "saved"))
        store.store("other", secret)
        File(tmp.root, "saved/identity").copyTo(file("identity"))
        assertFails { store.load("identity") }
        assertArrayEquals(secret, store.load("other"))
    }

    @Test
    fun badNamesAreRefused() {
        store.store("a", secret)
        val before = files()
        for (bad in listOf("", ".", "..", ".x", "a/b", "../x", "A", "a b", "a\n", "a\u0000", "ä", "x".repeat(65))) {
            assertFails { store.load(bad) }
            assertFails { store.store(bad, secret) }
            assertFails { store.delete(bad) }
        }
        assertEquals(before, files())
        for (good in listOf("disc-key-prev", "a.b_c-9", "-", "x".repeat(64))) {
            store.store(good, secret)
            assertArrayEquals(secret, store.load(good))
        }
    }

    @Test
    fun concurrentFirstUseMakesOneKey() {
        val threads = 8
        val pool = Executors.newFixedThreadPool(threads)
        try {
            repeat(5) {
                cleanUp()
                val stores = listOf(newStore(), newStore())
                val barrier = CyclicBarrier(threads)
                val jobs = (0 until threads).map { i ->
                    pool.submit(
                        Callable {
                            barrier.await(10, TimeUnit.SECONDS)
                            stores[i % 2].store("own-$i", byteArrayOf(i.toByte()))
                            stores[i % 2].store("shared", byteArrayOf(i.toByte()))
                            assertNotNull(stores[(i + 1) % 2].load("shared"))
                        },
                    )
                }
                jobs.forEach { it.get(60, TimeUnit.SECONDS) }
                for (i in 0 until threads) {
                    assertArrayEquals(byteArrayOf(i.toByte()), store.load("own-$i"))
                }
                assertEquals(threads + 1, files().size)
            }
        } finally {
            pool.shutdownNow()
        }
    }

    @Test
    fun leftoverOfAnInterruptedWriteIsHarmless() {
        // Before the first secret was complete: there is nothing to lose yet.
        dir.mkdir()
        val leftover = file(".identity.tmp")
        leftover.writeBytes(ByteArray(500) { 1 })
        assertNull(store.load("identity"))
        store.store("identity", secret)
        assertArrayEquals(secret, store.load("identity"))
        assertEquals(setOf("identity"), files().keys)

        leftover.writeBytes(ByteArray(500) { 1 })
        assertArrayEquals(secret, store.load("identity"))
        store.store("identity", byteArrayOf(1))
        assertArrayEquals(byteArrayOf(1), store.load("identity"))

        leftover.writeBytes(ByteArray(500) { 1 })
        store.delete("identity")
        assertEquals(emptySet<String>(), files().keys)
    }

    @Test
    fun aFailedWriteThrowsAndKeepsTheOldValue() {
        store.store("identity", secret)
        // In the way of the temporary file.
        file(".identity.tmp/x").mkdirs()
        assertFails { store.store("identity", byteArrayOf(1)) }
        assertArrayEquals(secret, store.load("identity"))
    }

    private fun keyInfo(): KeyInfo {
        val key = keystore.getKey(ALIAS, null) as SecretKey
        assertNull(key.encoded)
        return SecretKeyFactory.getInstance(key.algorithm, "AndroidKeyStore")
            .getKeySpec(key, KeyInfo::class.java) as KeyInfo
    }

    private fun logLevel(what: String, info: KeyInfo) {
        val level = if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.S) {
            when (info.securityLevel) {
                KeyProperties.SECURITY_LEVEL_SOFTWARE -> "software"
                KeyProperties.SECURITY_LEVEL_TRUSTED_ENVIRONMENT -> "TEE"
                KeyProperties.SECURITY_LEVEL_STRONGBOX -> "StrongBox"
                else -> "unknown (${info.securityLevel})"
            }
        } else {
            @Suppress("DEPRECATION")
            "secure hardware: ${info.isInsideSecureHardware}"
        }
        Log.i("NibbleTest", "Keystore key, $what: $level")
    }

    @Test
    fun keyProperties() {
        store.store("identity", secret)
        val info = keyInfo()
        assertEquals(256, info.keySize)
        assertEquals(KeyProperties.PURPOSE_ENCRYPT or KeyProperties.PURPOSE_DECRYPT, info.purposes)
        assertEquals(listOf(KeyProperties.BLOCK_MODE_GCM), info.blockModes.toList())
        assertEquals(listOf(KeyProperties.ENCRYPTION_PADDING_NONE), info.encryptionPaddings.toList())
        assertEquals(KeyProperties.ORIGIN_GENERATED, info.origin)
        assertFalse(info.isUserAuthenticationRequired)
        logLevel("default", info)
        // Keystore insists on choosing the IV.
        assertThrows(InvalidAlgorithmParameterException::class.java) {
            Cipher.getInstance("AES/GCM/NoPadding").init(
                Cipher.ENCRYPT_MODE,
                keystore.getKey(ALIAS, null),
                GCMParameterSpec(128, ByteArray(12)),
            )
        }
    }

    /** Asks for StrongBox even where there is none, as on the emulator: then it must fall back. */
    @Test
    fun strongBoxIsUsedOrFallsBack() {
        val strongBox = newStore(strongBox = true)
        strongBox.store("identity", secret)
        assertArrayEquals(secret, strongBox.load("identity"))
        logLevel("StrongBox requested", keyInfo())
    }

    @Test
    fun theNodeKeepsItsIdentityAndFailsWithoutTheKey() = runBlocking {
        val config = NibbleConfig(
            dataDir = tmp.newFolder("node").path,
            name = "node",
            kind = DeviceKind.PHONE,
            bindAddress = "127.0.0.1",
            loopbackDev = true,
            logLevel = LogLevel.INFO,
        )
        val first = NibbleNode.create(config, store)
        val id = first.identity().deviceId
        first.close()
        assertTrue("identity" in files())
        val second = NibbleNode.create(config, newStore())
        assertEquals(id, second.identity().deviceId)
        second.close()

        val before = files()
        keystore.deleteEntry(ALIAS)
        val error = runCatching { NibbleNode.create(config, newStore()) }.exceptionOrNull()
        assertTrue("$error", error is FfiException.Secrets)
        assertEquals(before, files())
        assertFalse(keystore.containsAlias(ALIAS))
    }
}

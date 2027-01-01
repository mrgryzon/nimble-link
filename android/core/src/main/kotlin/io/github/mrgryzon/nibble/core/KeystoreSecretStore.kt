// SPDX-License-Identifier: GPL-3.0-or-later
package io.github.mrgryzon.nibble.core

import android.content.Context
import android.content.pm.PackageManager
import android.security.keystore.KeyGenParameterSpec
import android.security.keystore.KeyProperties
import android.security.keystore.StrongBoxUnavailableException
import android.system.ErrnoException
import android.system.Os
import android.system.OsConstants
import io.github.mrgryzon.nibble.core.ffi.SecretStore
import java.io.DataInputStream
import java.io.File
import java.io.FileInputStream
import java.io.FileOutputStream
import java.nio.file.Files
import java.security.KeyStore
import javax.crypto.Cipher
import javax.crypto.KeyGenerator
import javax.crypto.SecretKey
import javax.crypto.spec.GCMParameterSpec

private const val PROVIDER = "AndroidKeyStore"
private const val TRANSFORMATION = "AES/GCM/NoPadding"
private const val KEY_BITS = 256

// File: version, IV, ciphertext with the tag at its end.
private const val FORMAT_VERSION: Byte = 1
private const val IV_BYTES = 12
private const val TAG_BYTES = 16
private const val HEADER_BYTES = 1 + IV_BYTES
private const val MAX_SECRET_BYTES = 64 shl 10
private const val MAX_FILE_BYTES = HEADER_BYTES + MAX_SECRET_BYTES + TAG_BYTES

/** The names that the core's `FileSecretStore` accepts. A leading dot is left for temporary files. */
private val NAME = Regex("[a-z0-9_-][a-z0-9._-]{0,63}")

/** For the whole process, so that two instances cannot both create the key. */
private val LOCK = Any()

/** A [KeystoreSecretStore] failed. The message never holds a secret. */
class SecretStoreException internal constructor(message: String, cause: Throwable? = null) :
    Exception(message, cause)

/**
 * Keeps each secret in a file of its own, encrypted with an AES key that never leaves the Android
 * Keystore (StrongBox if the phone has it). The files are in [Context.getNoBackupFilesDir]: a
 * copy on another device would be useless without the key.
 *
 * **It never replaces what it cannot read.** [load] returns null only if there is no file. A file
 * that is damaged, or whose Keystore key is gone, is a [SecretStoreException], and without the
 * key [store] fails too as long as there are files. Nothing is deleted or reset by itself. To
 * recover, the user clears the app's data (this removes files and key) and pairs every device
 * again.
 *
 * Safe from any thread and for several instances, but only in one process. Not for use before
 * the first unlock after a boot (direct boot), when the files cannot be seen.
 *
 * The caller wipes the arrays it passes in and gets back; this class makes no other copies.
 */
class KeystoreSecretStore internal constructor(
    context: Context,
    private val alias: String,
    private val directory: String,
    private val hasStrongBox: (Context) -> Boolean,
) : SecretStore {
    constructor(context: Context) : this(
        context,
        alias = "nibble.secrets.v1",
        directory = "secrets",
        hasStrongBox = {
            it.packageManager.hasSystemFeature(PackageManager.FEATURE_STRONGBOX_KEYSTORE)
        },
    )

    private val context: Context = context.applicationContext

    // Not in the constructor: the getter creates the parent directory.
    private val dir: File by lazy { File(this.context.noBackupFilesDir, directory) }

    override fun load(key: String): ByteArray? = access("load", key) {
        val blob = read(File(dir, key)) ?: return@access null
        if (blob.size < HEADER_BYTES + TAG_BYTES) throw SecretStoreException("the file is truncated")
        if (blob[0] != FORMAT_VERSION) throw SecretStoreException("unknown file version")
        val wrappingKey = findKey() ?: throw keyMissing()
        val cipher = Cipher.getInstance(TRANSFORMATION)
        val iv = GCMParameterSpec(TAG_BYTES * Byte.SIZE_BITS, blob, 1, IV_BYTES)
        cipher.init(Cipher.DECRYPT_MODE, wrappingKey, iv)
        cipher.updateAAD(aad(key))
        // Checked, because null would mean that there is no secret.
        checkNotNull(cipher.doFinal(blob, HEADER_BYTES, blob.size - HEADER_BYTES))
    }

    override fun store(key: String, value: ByteArray) = access("store", key) {
        if (value.size > MAX_SECRET_BYTES) throw SecretStoreException("the secret is too large")
        createDir()
        val cipher = Cipher.getInstance(TRANSFORMATION)
        cipher.init(Cipher.ENCRYPT_MODE, findKey() ?: createKey())
        check(cipher.iv.size == IV_BYTES)
        cipher.updateAAD(aad(key))
        write(key, byteArrayOf(FORMAT_VERSION) + cipher.iv + cipher.doFinal(value))
    }

    override fun delete(key: String) = access("delete", key) {
        val hadTemporary = Files.deleteIfExists(temporary(key).toPath())
        val hadFile = Files.deleteIfExists(File(dir, key).toPath())
        if (hadTemporary || hadFile) sync(dir)
    }

    private inline fun <T> access(what: String, name: String, block: () -> T): T {
        if (!NAME.matches(name)) throw SecretStoreException("invalid secret name")
        return synchronized(LOCK) {
            try {
                block()
            } catch (e: SecretStoreException) {
                throw e
            } catch (@Suppress("TooGenericExceptionCaught") e: Exception) {
                // I/O, and the many types that Keystore throws, checked and unchecked.
                throw SecretStoreException("cannot $what a secret", e)
            }
        }
    }

    /** Binds a file to its format and name, so that files cannot be swapped. */
    private fun aad(name: String) = byteArrayOf(FORMAT_VERSION) + name.toByteArray()

    private fun keyMissing() =
        SecretStoreException("the Keystore key is missing, but there are secrets encrypted with it")

    private fun findKey(): SecretKey? =
        KeyStore.getInstance(PROVIDER).apply { load(null) }.getKey(alias, null) as SecretKey?

    private fun createKey(): SecretKey {
        val hasSecrets = Files.newDirectoryStream(dir.toPath()).use { files ->
            files.any { !it.fileName.toString().startsWith(".") }
        }
        if (hasSecrets) throw keyMissing()
        if (hasStrongBox(context)) {
            try {
                return generateKey(strongBox = true)
            } catch (_: StrongBoxUnavailableException) {
                // It has no room or does not support this key: use the default.
            }
        }
        return generateKey(strongBox = false)
    }

    private fun generateKey(strongBox: Boolean): SecretKey {
        val purposes = KeyProperties.PURPOSE_ENCRYPT or KeyProperties.PURPOSE_DECRYPT
        // No user authentication and no setUnlockedDeviceRequired: sync runs while locked.
        val spec = KeyGenParameterSpec.Builder(alias, purposes)
            .setKeySize(KEY_BITS)
            .setBlockModes(KeyProperties.BLOCK_MODE_GCM)
            .setEncryptionPaddings(KeyProperties.ENCRYPTION_PADDING_NONE)
            .setRandomizedEncryptionRequired(true)
            .setIsStrongBoxBacked(strongBox)
            .build()
        return KeyGenerator.getInstance(KeyProperties.KEY_ALGORITHM_AES, PROVIDER)
            .apply { init(spec) }
            .generateKey()
    }

    private fun read(file: File): ByteArray? {
        val stat = try {
            Os.lstat(file.path)
        } catch (e: ErrnoException) {
            if (e.errno == OsConstants.ENOENT) return null
            throw e
        }
        if (!OsConstants.S_ISREG(stat.st_mode) || stat.st_size > MAX_FILE_BYTES) {
            throw SecretStoreException("not a regular file of a sane size")
        }
        val bytes = ByteArray(stat.st_size.toInt())
        DataInputStream(FileInputStream(file)).use { it.readFully(bytes) }
        return bytes
    }

    private fun createDir() {
        if (dir.isDirectory) return
        Os.mkdir(dir.path, OsConstants.S_IRWXU)
        sync(checkNotNull(dir.parentFile))
    }

    private fun temporary(name: String) = File(dir, ".$name.tmp")

    /**
     * Atomic, and durable on return. Not `android.util.AtomicFile`, which only logs a failed
     * sync or rename and does not sync the directory. A crash leaves the old file, and maybe a
     * temporary one, which nothing reads and the next write replaces.
     */
    private fun write(name: String, bytes: ByteArray) {
        val temporary = temporary(name)
        try {
            FileOutputStream(temporary).use {
                it.write(bytes)
                it.fd.sync()
            }
            Os.rename(temporary.path, File(dir, name).path)
        } catch (e: Exception) {
            temporary.delete()
            throw e
        }
        sync(dir)
    }

    private fun sync(directory: File) {
        val fd = Os.open(directory.path, OsConstants.O_RDONLY, 0)
        try {
            Os.fsync(fd)
        } finally {
            Os.close(fd)
        }
    }
}

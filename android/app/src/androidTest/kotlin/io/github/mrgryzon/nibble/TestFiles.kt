// SPDX-License-Identifier: GPL-3.0-or-later
package io.github.mrgryzon.nibble

import androidx.activity.ComponentActivity
import androidx.activity.result.contract.ActivityResultContracts
import android.content.Intent
import android.net.Uri
import android.os.ParcelFileDescriptor
import android.provider.DocumentsContract
import io.github.mrgryzon.nibble.core.ffi.FileFolder
import io.github.mrgryzon.nibble.core.ffi.FileInfo
import io.github.mrgryzon.nibble.core.ffi.FileSource
import io.github.mrgryzon.nibble.core.ffi.FileStorage
import io.github.mrgryzon.nibble.core.ffi.SharedRoot
import io.github.mrgryzon.nibble.core.ffi.FolderSharing
import io.github.mrgryzon.nibble.core.ffi.FolderReader
import io.github.mrgryzon.nibble.core.ffi.FolderEntry
import io.github.mrgryzon.nibble.core.ffi.FolderBlock
import io.github.mrgryzon.nibble.core.ffi.OpenFile
import io.github.mrgryzon.nibble.core.ffi.PartialFile
import io.github.mrgryzon.nibble.core.ffi.StorageException
import java.io.File
import java.io.RandomAccessFile
import java.security.MessageDigest
import java.util.concurrent.CountDownLatch
import java.util.concurrent.TimeUnit
import kotlinx.coroutines.CompletableDeferred
import kotlinx.coroutines.delay
import kotlinx.coroutines.withTimeout

/** Shared storage as the shell and the file managers see it. */
internal const val SHARED = "/storage/emulated/0"
internal const val RECEIVED = "$SHARED/$DEFAULT_FOLDER"

/** The other device's storage: plain files in a folder of the cache. */
internal class DirStorage(val dir: File) : FileStorage, FileFolder {
    override fun defaultFolder(): String = dir.path

    override fun openFolder(folder: String): FileFolder {
        dir.mkdirs()
        return this
    }

    override fun create(partial: String): PartialFile {
        File(dir, partial).delete()
        return Unfinished(File(dir, partial))
    }

    override fun reopen(partial: String): PartialFile =
        File(dir, partial).takeIf { it.isFile }?.let(::Unfinished) ?: throw StorageException.Missing()

    override fun delete(partial: String) {
        File(dir, partial).delete()
    }

    override fun freeSpace() = dir.usableSpace.toULong()

    private class Unfinished(private val file: File) : PartialFile {
        private val open = RandomAccessFile(file, "rw")

        override fun size() = open.length().toULong()

        override fun readAt(offset: ULong, max: UInt): ByteArray {
            open.seek(offset.toLong())
            val buffer = ByteArray(max.toInt())
            val n = open.read(buffer)
            return if (n <= 0) ByteArray(0) else buffer.copyOf(n)
        }

        override fun writeAt(offset: ULong, data: ByteArray) {
            open.seek(offset.toLong())
            open.write(data)
        }

        override fun finish(name: String): String {
            check(file.renameTo(File(file.parentFile, name)))
            return name
        }

        override fun release() = open.close()
    }
}

/**
 * How the other device shares: plain folders of the cache. Listing waits while [hold]; a folder
 * called [HUGE] has more entries than a list takes.
 */
internal class DirShares : FolderSharing {
    @Volatile
    var hold: CountDownLatch? = null

    override fun resolve(folder: String) = SharedRoot(folder, File(folder).name)

    private fun at(location: String, path: List<String>) = path.fold(File(location), ::File)

    override fun list(location: String, path: List<String>): FolderReader {
        hold?.await(30, TimeUnit.SECONDS)
        val folder = at(location, path)
        val files = folder.listFiles() ?: throw StorageException.Missing()
        var blocks = if (folder.name == HUGE) {
            (0 until 10_001).map { FolderEntry("made up $it", false, 1u, 0) }.chunked(500)
        } else {
            files.map {
                FolderEntry(it.name, it.isDirectory, it.length().toULong(), it.lastModified())
            }.chunked(500)
        }.iterator()
        return object : FolderReader {
            override fun nextBlock() = if (blocks.hasNext()) FolderBlock(blocks.next(), 0u) else null

            override fun release() = Unit
        }
    }

    override fun `open`(location: String, path: List<String>): OpenFile {
        val file = at(location, path)
        if (!file.isFile) throw StorageException.Missing()
        return object : OpenFile {
            private val open = RandomAccessFile(file, "r")

            override fun info() = FileInfo(file.name, open.length().toULong(), "1")

            override fun readAt(offset: ULong, max: UInt): ByteArray {
                open.seek(offset.toLong())
                val buffer = ByteArray(max.toInt())
                val n = open.read(buffer)
                return if (n <= 0) ByteArray(0) else buffer.copyOf(n)
            }

            override fun release() = open.close()
        }
    }

    companion object {
        const val HUGE = "huge"
    }
}

/** The byte at [at] of a made-up file. */
private fun byteAt(at: Long) = (at * 31 + (at ushr 16)).toByte()

private fun bytes(offset: Long, count: Int) = ByteArray(count) { byteAt(offset + it) }

/** A file of [size] made-up bytes that is nowhere on the disk. */
internal class MadeUp(private val name: String, private val size: Long) : FileSource, OpenFile {
    override fun open(): OpenFile = this

    override fun info() = FileInfo(name, size.toULong(), "1")

    override fun readAt(offset: ULong, max: UInt) =
        bytes(offset.toLong(), minOf(max.toLong(), size - offset.toLong()).toInt())

    override fun release() = Unit

    fun hash(): String {
        val digest = MessageDigest.getInstance("SHA-256")
        var at = 0L
        while (at < size) {
            val block = bytes(at, minOf(1L shl 20, size - at).toInt())
            digest.update(block)
            at += block.size
        }
        return digest.digest().joinToString("") { "%02x".format(it) }
    }
}

internal fun hash(file: File): String {
    val digest = MessageDigest.getInstance("SHA-256")
    val buffer = ByteArray(1 shl 20)
    file.inputStream().use {
        while (true) {
            val n = it.read(buffer)
            if (n < 0) break
            digest.update(buffer, 0, n)
        }
    }
    return digest.digest().joinToString("") { "%02x".format(it) }
}

/** Taps the first of [texts] that shows up, in our app or the system's. */
private suspend fun tapOneOf(vararg texts: String) {
    var found: String? = null
    await("one of ${texts.toList()}") {
        found = texts.firstOrNull { shown(it) }
        found != null
    }
    tap(found!!)
}

/**
 * The user picks `Documents/`[name] (made first) in the system's folder picker, as for "Change".
 */
internal suspend fun pickFolder(name: String): Uri {
    shell("mkdir -p $SHARED/Documents/$name")
    val activity = openMain() as ComponentActivity
    val picked = CompletableDeferred<Uri?>()
    onMain {
        activity.activityResultRegistry
            .register("test", ActivityResultContracts.OpenDocumentTree()) { picked.complete(it) }
            .launch(
                DocumentsContract.buildDocumentUri(STORAGE_PROVIDER, "primary:Documents/$name"),
            )
    }
    tapOneOf("Use this folder", "USE THIS FOLDER")
    delay(500)
    tapOneOf("Allow", "ALLOW")
    val tree = checkNotNull(withTimeout(WAIT) { picked.await() })
    context.contentResolver.takePersistableUriPermission(
        tree,
        Intent.FLAG_GRANT_READ_URI_PERMISSION or Intent.FLAG_GRANT_WRITE_URI_PERMISSION,
    )
    onMain { activity.finish() }
    return tree
}

/** [script] in a real shell, as another app sees the shared storage. */
internal fun sh(script: String): String {
    val (out, input) = instrumentation.uiAutomation.executeShellCommandRw("sh")
    ParcelFileDescriptor.AutoCloseOutputStream(input).use { it.write("$script\n".toByteArray()) }
    return ParcelFileDescriptor.AutoCloseInputStream(out).use { it.readBytes().decodeToString() }
}

internal fun names(path: String): List<String> = sh("ls -A \"$path\"").lines().filter { it.isNotEmpty() }

internal fun content(path: String, name: String): String = sh("cat \"$path/$name\"")

internal fun exists(path: String, name: String) = name in names(path)

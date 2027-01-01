// SPDX-License-Identifier: GPL-3.0-or-later
package io.github.mrgryzon.nibble

import android.content.ContentProviderClient
import android.content.Context
import android.net.Uri
import android.os.CancellationSignal
import android.os.ParcelFileDescriptor
import android.os.StatFs
import android.os.SystemClock
import android.provider.OpenableColumns
import android.system.ErrnoException
import android.system.Os
import android.system.OsConstants
import android.system.StructPollfd
import android.util.Log
import io.github.mrgryzon.nibble.core.ffi.FileInfo
import io.github.mrgryzon.nibble.core.ffi.FileSource
import io.github.mrgryzon.nibble.core.ffi.OpenFile
import io.github.mrgryzon.nibble.core.ffi.StorageException
import java.io.File
import java.io.FileNotFoundException
import java.io.FileOutputStream
import java.io.IOException
import java.util.UUID
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.MainScope
import kotlinx.coroutines.async
import kotlinx.coroutines.withTimeoutOrNull

private const val TAG = "NibbleFiles"

/** How long a provider gets to say what a file is, and how long it may send nothing. */
private const val ANSWER_MS = 10_000L
private const val STALL_MS = 30_000L
private const val CLOCK_STEP_MS = 20L

/** A copy never takes the last of the phone's space. */
private const val SPACE_LEFT = 200L shl 20
private const val MAX_NAME = 1024

/*
 * Files to send. A URI is another app's, and so is everything its provider says.
 *
 * The core opens a file anew for each request and compares its size and time of change. That works
 * for a real file. Anything else (a pipe, a file that a provider makes up as it is read or anew for
 * each open) is copied to the cache first.
 */

private fun open(context: Context, uri: Uri): ParcelFileDescriptor =
    context.contentResolver.openFileDescriptor(uri, "r") ?: throw StorageException.Failed()

/**
 * Does [uri] give the same file each time it is opened? Some providers write a new one for every
 * open, which the core would take for a change.
 */
private fun staysTheSame(context: Context, uri: Uri): Boolean {
    fun seen() = open(context, uri).use { pfd ->
        if (!isPlainFile(pfd)) return@use null
        val stat = Os.fstat(pfd.fileDescriptor)
        listOf(stat.st_dev, stat.st_ino, stat.st_size, stat.st_mtim.tv_sec, stat.st_mtim.tv_nsec)
    }
    val first = seen() ?: return false
    // Two writes within one step of the file system's clock get the same time of change.
    Thread.sleep(CLOCK_STEP_MS)
    return first == seen()
}

/** Is this a file of the file system? */
private fun isPlainFile(pfd: ParcelFileDescriptor): Boolean {
    val stat = Os.fstat(pfd.fileDescriptor)
    if (!OsConstants.S_ISREG(stat.st_mode) || stat.st_size < 0) return false
    val path = Os.readlink("/proc/self/fd/${pfd.fd}")
    // Not /mnt/appfuse, where the files of `StorageManager.openProxyFileDescriptor` are.
    return path.startsWith("/storage/") || path.startsWith("/data/") || path.startsWith("/mnt/media_rw/")
}

internal class OpenedFile(private val pfd: ParcelFileDescriptor, private val name: String) : OpenFile {
    override fun info() = access {
        val stat = Os.fstat(pfd.fileDescriptor)
        val changed = stat.st_mtim
        FileInfo(name, stat.st_size.toULong(), "${changed.tv_sec}.${changed.tv_nsec}")
    }

    override fun readAt(offset: ULong, max: UInt) =
        access { readAt(pfd, offset.toLong(), max.toInt()) }

    override fun release() = access { pfd.close() }
}

private class UriSource(
    private val context: Context,
    private val uri: Uri,
    private val name: String,
) : FileSource {
    override fun open(): OpenFile = access {
        val pfd = open(context, uri)
        if (!isPlainFile(pfd)) {
            pfd.close()
            throw StorageException.WrongKind()
        }
        OpenedFile(pfd, name)
    }
}

private class CopiedSource(private val file: File, private val name: String) : FileSource {
    override fun open(): OpenFile = access {
        OpenedFile(ParcelFileDescriptor.open(file, ParcelFileDescriptor.MODE_READ_ONLY), name)
    }
}

/** The copies of one offer, in a folder of the cache that is deleted when the transfer is over. */
internal class Copies private constructor(private val folder: File) {
    private var files = 0

    fun next(): File {
        if (!folder.isDirectory && !folder.mkdirs()) throw IOException("no folder for copies")
        return File(folder, "${files++}")
    }

    fun delete() {
        folder.deleteRecursively()
    }

    companion object {
        private fun root(context: Context) = File(context.cacheDir, "outgoing")

        fun of(context: Context) = Copies(File(root(context), UUID.randomUUID().toString()))

        /** Offers live only as long as the node: at its start and end no copy is needed. */
        fun clean(context: Context) {
            root(context).deleteRecursively()
        }
    }
}

internal object FileSources {
    /** A provider that hangs keeps its thread: no more than these can be lost to that. */
    private val readers = Dispatchers.IO.limitedParallelism(4)
    private val reads = MainScope()

    /** Null if [uri] cannot be read, or a copy of it does not fit. */
    suspend fun prepare(context: Context, uri: Uri, copies: Copies): FileSource? {
        if (!mayRead(context, uri)) return null
        val signal = CancellationSignal()
        val heard = Heard()
        // Not a child of the caller: a call into the provider may never return.
        val reading = reads.async(readers) { read(context, uri, copies, signal, heard) }
        while (true) {
            val done = withTimeoutOrNull(ANSWER_MS) { reading.await() to true }
            if (done != null) return done.first
            // A long copy may take any time, as long as bytes arrive.
            if (SystemClock.elapsedRealtime() - heard.at > STALL_MS) break
        }
        reading.cancel()
        reads.async(Dispatchers.IO) { runCatching { signal.cancel() } }
        Log.w(TAG, "the app behind a file did not answer")
        return null
    }

    private class Heard {
        @Volatile
        var at = SystemClock.elapsedRealtime()
    }

    private fun read(
        context: Context,
        uri: Uri,
        copies: Copies,
        signal: CancellationSignal,
        heard: Heard,
    ): FileSource? = try {
        val name = name(context, uri)
        val direct = try {
            staysTheSame(context, uri)
        } catch (_: FileNotFoundException) {
            false // A part of a file, for example: read below.
        }
        heard.at = SystemClock.elapsedRealtime()
        if (direct) {
            UriSource(context, uri, name)
        } else {
            copy(context, uri, copies.next(), signal, heard)?.let { CopiedSource(it, name) }
        }
    } catch (e: IOException) {
        unreadable(e)
    } catch (e: ErrnoException) {
        unreadable(e)
    } catch (e: StorageException) {
        unreadable(e)
    } catch (e: RuntimeException) {
        unreadable(e) // No permission, or whatever the provider throws.
    }

    /** Only the kind: the message is another app's. */
    private fun unreadable(e: Exception): FileSource? {
        Log.w(TAG, "cannot read a file: ${e.javaClass.simpleName}")
        return null
    }

    /** What the provider calls it; the core replaces what a receiver would refuse. */
    private fun name(context: Context, uri: Uri): String {
        val shown = runCatching {
            context.contentResolver
                .query(uri, arrayOf(OpenableColumns.DISPLAY_NAME), null, null, null)
                ?.use { if (it.moveToFirst()) it.getString(0) else null }
        }.getOrNull()
        return (shown?.takeIf { it.isNotEmpty() } ?: uri.lastPathSegment?.substringAfterLast('/'))
            .orEmpty().take(MAX_NAME)
    }

    private fun copy(
        context: Context,
        uri: Uri,
        to: File,
        signal: CancellationSignal,
        heard: Heard,
    ): File? {
        // Unstable: if the other app dies while we read, the system must not end us with it.
        val client: ContentProviderClient =
            context.contentResolver.acquireUnstableContentProviderClient(uri) ?: return null
        client.use {
            val asset = it.openTypedAssetFile(uri, "*/*", null, signal) ?: return null
            asset.use { file ->
                val fd = file.fileDescriptor
                if (file.startOffset > 0) Os.lseek(fd, file.startOffset, OsConstants.SEEK_SET)
                var left = if (file.declaredLength >= 0) file.declaredLength else Long.MAX_VALUE
                val space = StatFs(context.cacheDir.path).availableBytes - SPACE_LEFT
                var size = 0L
                val buffer = ByteArray(256 * 1024)
                val poll = StructPollfd().apply {
                    this.fd = fd
                    events = OsConstants.POLLIN.toShort()
                }
                FileOutputStream(to).use { out ->
                    while (left > 0) {
                        if (SystemClock.elapsedRealtime() - heard.at > STALL_MS) {
                            throw IOException("too slow")
                        }
                        // Never blocks in read: a pipe that nothing is written to would hold us.
                        if (Os.poll(arrayOf(poll), 100) == 0) continue
                        val n = Os.read(fd, buffer, 0, minOf(left, buffer.size.toLong()).toInt())
                        if (n <= 0) break
                        size += n
                        if (size > space) throw IOException("no space")
                        out.write(buffer, 0, n)
                        left -= n
                        heard.at = SystemClock.elapsedRealtime()
                    }
                }
                file.parcelFileDescriptor.checkError()
            }
        }
        return to
    }
}

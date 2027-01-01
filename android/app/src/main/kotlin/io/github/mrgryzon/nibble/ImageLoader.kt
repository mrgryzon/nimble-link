// SPDX-License-Identifier: GPL-3.0-or-later
package io.github.mrgryzon.nibble

import android.content.ContentProviderClient
import android.content.Context
import android.graphics.Bitmap
import android.graphics.ImageDecoder
import android.net.Uri
import android.os.CancellationSignal
import android.os.SystemClock
import android.system.ErrnoException
import android.system.Os
import android.system.OsConstants
import android.system.StructPollfd
import android.util.Log
import io.github.mrgryzon.nibble.core.ffi.ImageFormat
import io.github.mrgryzon.nibble.core.ffi.maxImageBytes
import java.io.ByteArrayOutputStream
import java.io.IOException
import java.nio.ByteBuffer
import kotlin.math.sqrt
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.MainScope
import kotlinx.coroutines.async
import kotlinx.coroutines.withContext
import kotlinx.coroutines.withTimeoutOrNull

private const val TAG = "NibbleImage"

/** How long another app's provider gets to hand over a picture. */
internal const val IMAGE_READ_MS = 8_000L

/** JPEG's, when a PNG is not to be had. */
private const val QUALITY = 90

internal sealed interface Loaded {
    class Image(val format: ImageFormat, val data: ByteArray) : Loaded

    data object TooLarge : Loaded

    data object Unreadable : Loaded
}

/** May the app read what [uri] names (see the pure [mayRead])? */
internal fun mayRead(context: Context, uri: Uri): Boolean {
    val authority = uri.authority?.substringAfterLast('@')
    val provider = authority?.let { context.packageManager.resolveContentProvider(it, 0) }
    return mayRead(uri.scheme, uri.authority, provider?.packageName, context.packageName)
}

/**
 * Turns another app's `content://` URI into what is sent. The provider behind it is not trusted:
 * it may hang, never end, or say anything about its size.
 *
 * Memory at its worst: the source (up to the limit of 20 MiB), the decoded picture ([MAX_PIXELS]
 * at 4 bytes, 200 MB; twice that for one with 16 bits a channel) and the result being written
 * (up to the limit, about three times that while the buffer grows and is copied).
 */
internal object ImageLoader {
    /** A provider that hangs keeps its thread: no more than these can be lost to that. */
    private val readers = Dispatchers.IO.limitedParallelism(4)
    private val reads = MainScope()

    /** [done] is called once the URI is not needed any more. */
    suspend fun load(context: Context, uri: Uri, done: () -> Unit): Loaded {
        val limit = maxImageBytes().toInt()
        val source = try {
            read(context.applicationContext, uri, limit)
        } finally {
            done()
        }
        return when (source) {
            is Source.Bytes -> withContext(Dispatchers.Default) { convert(source.data, limit) }
            Source.TooLarge -> Loaded.TooLarge
            Source.Failed -> Loaded.Unreadable
        }
    }

    private sealed interface Source {
        class Bytes(val data: ByteArray) : Source

        data object TooLarge : Source

        data object Failed : Source
    }

    private suspend fun read(context: Context, uri: Uri, limit: Int): Source {
        val signal = CancellationSignal()
        val deadline = SystemClock.elapsedRealtime() + IMAGE_READ_MS
        // Not a child of the caller: a call into the provider may never return.
        val reading = reads.async(readers) { readNow(context, uri, limit, deadline, signal) }
        return withTimeoutOrNull(IMAGE_READ_MS) { reading.await() } ?: run {
            reading.cancel()
            // It can block too, if the provider does.
            reads.async(Dispatchers.IO) { runCatching { signal.cancel() } }
            Log.w(TAG, "the app behind an image did not answer")
            Source.Failed
        }
    }

    private fun readNow(
        context: Context,
        uri: Uri,
        limit: Int,
        deadline: Long,
        signal: CancellationSignal,
    ): Source = try {
        // Unstable: if the other app dies while we read, the system must not end us with it.
        val client: ContentProviderClient? =
            context.contentResolver.acquireUnstableContentProviderClient(uri)
        client?.use {
            it.openTypedAssetFile(uri, "*/*", null, signal)?.use { file ->
                val fd = file.fileDescriptor
                if (file.startOffset > 0) Os.lseek(fd, file.startOffset, OsConstants.SEEK_SET)
                // A part of a file ends where it says; how much there is, is counted.
                var left = if (file.declaredLength >= 0) file.declaredLength else Long.MAX_VALUE
                val out = ByteArrayOutputStream()
                val buffer = ByteArray(64 * 1024)
                val poll = StructPollfd().apply {
                    this.fd = fd
                    events = OsConstants.POLLIN.toShort()
                }
                while (left > 0) {
                    if (SystemClock.elapsedRealtime() >= deadline) throw IOException("too slow")
                    // Never blocks in read: a pipe that nothing is written to would hold us.
                    if (Os.poll(arrayOf(poll), 100) == 0) continue
                    val count = Os.read(fd, buffer, 0, minOf(left, buffer.size.toLong()).toInt())
                    if (count <= 0) break
                    if (out.size() + count > limit) return Source.TooLarge
                    out.write(buffer, 0, count)
                    left -= count
                }
                file.parcelFileDescriptor.checkError()
                if (out.size() == 0) Source.Failed else Source.Bytes(out.toByteArray())
            }
        } ?: Source.Failed
    } catch (e: IOException) {
        failed(e)
    } catch (e: ErrnoException) {
        failed(e)
    } catch (e: RuntimeException) {
        failed(e) // No permission, or whatever the provider throws.
    } catch (_: OutOfMemoryError) {
        Log.w(TAG, "not enough memory for an image")
        Source.TooLarge
    }

    /** Only the kind: the message is another app's. */
    private fun failed(e: Exception): Source {
        Log.w(TAG, "cannot read an image: ${e.javaClass.simpleName}")
        return Source.Failed
    }

    /** Ends the decoding after the header. */
    private class Keep : RuntimeException()

    private fun convert(data: ByteArray, limit: Int): Loaded {
        val format = sniff(data)
        val own = format.carried?.let { Loaded.Image(it, data) }
        if (format == SourceFormat.PNG && own != null) return own
        return try {
            val decoded = decode(data, format) ?: return own ?: Loaded.Unreadable
            val (bitmap, scaled) = decoded
            try {
                encode(bitmap, scaled, format, own, limit)
            } finally {
                bitmap.recycle()
            }
        } catch (e: IOException) {
            Log.w(TAG, "cannot decode an image: ${e.javaClass.simpleName}")
            Loaded.Unreadable
        } catch (e: RuntimeException) {
            Log.w(TAG, "cannot decode an image: ${e.javaClass.simpleName}")
            Loaded.Unreadable
        } catch (_: OutOfMemoryError) {
            Log.w(TAG, "not enough memory for an image")
            own ?: Loaded.TooLarge
        }
    }

    /** Null: the bytes are to go as they are. */
    private fun decode(data: ByteArray, format: SourceFormat): Pair<Bitmap, Boolean>? = try {
        var scaled = false
        val source = ImageDecoder.createSource(ByteBuffer.wrap(data))
        val bitmap = ImageDecoder.decodeBitmap(source) { decoder, info, _ ->
            val pixels = info.size.width.toLong() * info.size.height
            if (conversion(format, info.isAnimated, pixels) == Conversion.NONE) throw Keep()
            decoder.allocator = ImageDecoder.ALLOCATOR_SOFTWARE
            if (pixels > MAX_PIXELS) {
                scaled = true
                // Only for the JPEG of a format that is not carried: made smaller.
                val scale = sqrt(MAX_PIXELS.toDouble() / pixels)
                decoder.setTargetSize(
                    (info.size.width * scale).toInt().coerceAtLeast(1),
                    (info.size.height * scale).toInt().coerceAtLeast(1),
                )
            }
        }
        bitmap to scaled
    } catch (_: Keep) {
        null
    }

    private fun encode(
        bitmap: Bitmap,
        scaled: Boolean,
        format: SourceFormat,
        own: Loaded.Image?,
        limit: Int,
    ): Loaded {
        if (!scaled) {
            compress(bitmap, Bitmap.CompressFormat.PNG, limit)
                ?.let { return Loaded.Image(ImageFormat.PNG, it) }
        }
        if (withoutPng(format) == Conversion.NONE) return own ?: Loaded.TooLarge
        return compress(bitmap, Bitmap.CompressFormat.JPEG, limit)
            ?.let { Loaded.Image(ImageFormat.JPEG, it) }
            ?: Loaded.TooLarge
    }

    /** Null if the result would be larger than [limit]. */
    private fun compress(bitmap: Bitmap, format: Bitmap.CompressFormat, limit: Int): ByteArray? {
        var over = false
        val out = object : ByteArrayOutputStream() {
            override fun write(b: ByteArray, off: Int, len: Int) {
                if (size() + len > limit) {
                    over = true
                    throw IOException("too large")
                }
                super.write(b, off, len)
            }
        }
        val done = bitmap.compress(format, QUALITY, out)
        return if (done && !over) out.toByteArray() else null
    }
}

// SPDX-License-Identifier: GPL-3.0-or-later
package io.github.mrgryzon.nibble

import android.graphics.BitmapFactory
import android.net.Uri
import android.os.SystemClock
import io.github.mrgryzon.nibble.core.ffi.ImageFormat
import java.io.File
import kotlinx.coroutines.runBlocking
import org.junit.Assert.assertArrayEquals
import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertTrue
import org.junit.Test

/** The highest resident size of the process since [reset], in MB. */
internal object Peak {
    private fun status(key: String) = File("/proc/self/status").readLines()
        .first { it.startsWith(key) }.filter(Char::isDigit).toLong() / 1024

    fun reset(): Long {
        Runtime.getRuntime().gc()
        File("/proc/self/clear_refs").writeText("5")
        return status("VmRSS")
    }

    fun read() = status("VmHWM")
}

/** Reading and converting another app's picture, without a node. */
class ImageLoaderTest {
    private suspend fun load(uri: Uri): Loaded {
        var done = false
        val result = ImageLoader.load(context, uri) { done = true }
        assertTrue("the URI is still held", done)
        return result
    }

    private suspend fun image(uri: Uri) = load(uri) as Loaded.Image

    private fun size(data: ByteArray) =
        BitmapFactory.decodeByteArray(data, 0, data.size).let { it.width to it.height }

    @Test
    fun pngGoesUnchanged() = runBlocking {
        for (name in listOf("png", "slice")) {
            val got = image(exported(name))
            assertEquals(ImageFormat.PNG, got.format)
            assertArrayEquals(bytes("png"), got.data)
        }
        assertArrayEquals(bytes("max"), image(exported("max")).data)
    }

    @Test
    fun otherFormatsBecomePng() = runBlocking {
        for (name in listOf("jpeg", "webp", "gif")) {
            val got = image(exported(name))
            assertEquals(name, ImageFormat.PNG, got.format)
            assertEquals(name, SourceFormat.PNG, sniff(got.data))
            assertEquals(name, size(bytes(name)), size(got.data))
        }
    }

    @Test
    fun animationStays() = runBlocking {
        val got = image(exported("animated"))
        assertEquals(ImageFormat.GIF, got.format)
        assertArrayEquals(bytes("animated"), got.data)
    }

    @Test
    fun aPhotographBecomesPngAndOneTooLargeAsPngStays() = runBlocking {
        for (name in listOf("photo", "noise")) {
            val source = bytes(name)
            val before = Peak.reset()
            val start = SystemClock.elapsedRealtime()
            val got = image(exported(name))
            val time = SystemClock.elapsedRealtime() - start
            measured(
                "$name: 12 MP JPEG of ${source.size} bytes -> ${got.format} of ${got.data.size} " +
                    "bytes in $time ms, resident $before -> ${Peak.read()} MB",
            )
            if (name == "photo") {
                assertEquals(ImageFormat.PNG, got.format)
                assertEquals(4000 to 3000, size(got.data))
            } else {
                assertEquals(ImageFormat.JPEG, got.format)
                assertEquals(source.size, got.data.size)
            }
        }
    }

    @Test
    fun tooLargeIsRefusedWhateverTheStatedSize() = runBlocking {
        assertEquals(Loaded.TooLarge, load(exported("big")))
        assertEquals(Loaded.TooLarge, load(exported("endless")))
    }

    @Test
    fun aProviderThatHangsIsGivenUp() = runBlocking {
        for (name in listOf("hang", "stuck")) {
            val start = SystemClock.elapsedRealtime()
            assertEquals(name, Loaded.Unreadable, load(exported(name)))
            val time = SystemClock.elapsedRealtime() - start
            assertTrue("$name: $time ms", time < IMAGE_READ_MS + 2_000)
        }
        // And the next one is read.
        assertArrayEquals(bytes("png"), image(exported("png")).data)
    }

    @Test
    fun whatCannotBeReadIsSaidSo() = runBlocking {
        assertEquals(Loaded.Unreadable, load(exported("broken")))
        assertEquals(Loaded.Unreadable, load(exported("nothing")))
        // No grant for the one that is not exported.
        assertEquals(Loaded.Unreadable, load(theirs("png")))
        assertEquals(Loaded.Unreadable, load(Uri.parse("content://no.such.provider/x")))
    }

    @Test
    fun filesAndOurOwnProviderAreNeverRead() {
        assertFalse(mayRead(context, Uri.parse("file:///proc/self/maps")))
        assertFalse(mayRead(context, Uri.parse("content://${context.packageName}.clips/clips/a.png")))
        assertFalse(mayRead(context, Uri.parse("content://0@${context.packageName}.clips/clips/a.png")))
        assertTrue(mayRead(context, theirs("png")))
        assertTrue(mayRead(context, exported("png")))
    }
}

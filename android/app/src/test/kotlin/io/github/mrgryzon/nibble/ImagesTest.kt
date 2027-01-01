// SPDX-License-Identifier: GPL-3.0-or-later
package io.github.mrgryzon.nibble

import io.github.mrgryzon.nibble.core.ffi.ImageFormat
import java.io.File
import org.junit.Assert.assertArrayEquals
import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertTrue
import org.junit.Rule
import org.junit.Test
import org.junit.rules.TemporaryFolder

private const val OWN = "io.github.mrgryzon.nibble"

class ImagesTest {
    @get:Rule
    val tmp = TemporaryFolder()

    private fun bytes(vararg values: Int) = ByteArray(values.size) { values[it].toByte() }

    @Test
    fun theSignatureSaysTheFormat() {
        val png = bytes(0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a, 0)
        assertEquals(SourceFormat.PNG, sniff(png))
        assertEquals(SourceFormat.JPEG, sniff(bytes(0xff, 0xd8, 0xff, 0xe0)))
        assertEquals(SourceFormat.WEBP, sniff("RIFF1234WEBPVP8 ".toByteArray()))
        assertEquals(SourceFormat.GIF, sniff("GIF87a".toByteArray()))
        assertEquals(SourceFormat.GIF, sniff("GIF89a".toByteArray()))
        for (other in listOf("", "GIF", "RIFF1234WAVE", "\u0000\u0000\u0000\u0018ftypheic")) {
            assertEquals(SourceFormat.OTHER, sniff(other.toByteArray()))
        }
        assertEquals(SourceFormat.OTHER, sniff(png.copyOf(7)))
    }

    @Test
    fun whatIsConverted() {
        val small = 12_000_000L
        val huge = MAX_PIXELS + 1
        for (animated in listOf(false, true)) {
            assertEquals(Conversion.NONE, conversion(SourceFormat.PNG, animated, small))
        }
        assertEquals(Conversion.PNG, conversion(SourceFormat.JPEG, false, small))
        assertEquals(Conversion.PNG, conversion(SourceFormat.WEBP, false, small))
        assertEquals(Conversion.PNG, conversion(SourceFormat.GIF, false, small))
        assertEquals(Conversion.PNG, conversion(SourceFormat.OTHER, false, MAX_PIXELS))
        // An animated HEIF or AVIF is not carried: its first picture is sent.
        assertEquals(Conversion.PNG, conversion(SourceFormat.OTHER, true, small))
        assertEquals(Conversion.NONE, conversion(SourceFormat.GIF, true, small))
        assertEquals(Conversion.NONE, conversion(SourceFormat.WEBP, true, small))
        assertEquals(Conversion.NONE, conversion(SourceFormat.JPEG, false, huge))
        assertEquals(Conversion.JPEG, conversion(SourceFormat.OTHER, false, huge))
        assertEquals(Conversion.JPEG, withoutPng(SourceFormat.OTHER))
        assertEquals(Conversion.NONE, withoutPng(SourceFormat.JPEG))
    }

    @Test
    fun onlyAnotherAppsContentIsRead() {
        assertTrue(mayRead("content", "com.example.photos", "com.example", OWN))
        assertTrue(mayRead("content", "media", null, OWN))
        assertTrue(mayRead("content", "$OWN.test.images", "$OWN.test", OWN))
        for (scheme in listOf("file", "http", "android.resource", null)) {
            assertFalse(mayRead(scheme, "media", null, OWN))
        }
        assertFalse(mayRead("content", null, null, OWN))
        assertFalse(mayRead("content", "", null, OWN))
        for (authority in listOf("$OWN.clips", "0@$OWN.clips", "$OWN.androidx-startup")) {
            assertFalse(authority, mayRead("content", authority, null, OWN))
        }
        assertFalse(mayRead("content", "anything", OWN, OWN))
    }

    @Test
    fun onlyTheFileOfTheCurrentClipStays() {
        val dir = File(tmp.root, "clips")
        val files = ImageFiles(dir)
        fun names() = dir.list().orEmpty().sorted()
        val first = imageFileName("aaaa.1", ImageFormat.PNG, false)
        val tenth = imageFileName("aaaa.10", ImageFormat.JPEG, false)
        val secret = imageFileName("aaaa.2", ImageFormat.WEBP, true)
        assertEquals("aaaa.2.secret.webp", secret)

        val data = byteArrayOf(1, 2, 3)
        assertArrayEquals(data, files.write(first, data).readBytes())
        val kept = files.write(tenth, data)
        files.write(secret, data)
        // Not the one whose number only begins the same way.
        files.delete("aaaa.1")
        assertEquals(listOf(tenth, secret), names())
        files.forgetSensitive()
        assertEquals(listOf(tenth), names())
        files.write(first, data)
        files.keepOnly(kept)
        assertEquals(listOf(tenth), names())

        // At the start: the newest may still be on the clipboard; a sensitive one not.
        kept.setLastModified(1_000_000)
        files.write(first, data).setLastModified(2_000_000)
        files.write(secret, data).setLastModified(3_000_000)
        File(dir, "half.png$TEMPORARY_SUFFIX").writeBytes(data)
        files.cleanAtStart()
        assertEquals(listOf(first), names())
        files.keepOnly(null)
        assertEquals(emptyList<String>(), names())

        // What is being written right now is left alone.
        File(dir, "new.png$TEMPORARY_SUFFIX").writeBytes(data)
        files.keepOnly(null)
        assertEquals(listOf("new.png$TEMPORARY_SUFFIX"), names())
    }
}

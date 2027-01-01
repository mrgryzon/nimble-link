// SPDX-License-Identifier: GPL-3.0-or-later
package io.github.mrgryzon.nibble

import kotlin.random.Random
import org.junit.Assert.assertEquals
import org.junit.Assert.assertNull
import org.junit.Test

private const val SCALE = 4
private const val PADDING = 24
private const val DARK: Byte = 16
private const val LIGHT = 235.toByte()

/** A camera's luminance plane: rows are longer than the picture, the last one is not. */
private class Plane(val bytes: ByteArray, val stride: Int, val width: Int, val height: Int) {
    fun decode() = decodeQr(bytes, stride, width, height)
}

/** [text] as a code in a picture that is wider than high, turned by quarter [turns]. */
private fun picture(text: String, turns: Int = 0, inverted: Boolean = false): Plane {
    val matrix = qrMatrix(text)
    val side = matrix.width * SCALE
    val width = if (turns % 2 == 0) side + 80 else side
    val height = if (turns % 2 == 0) side else side + 80
    val stride = width + PADDING
    // The padding is junk that must not be read.
    val bytes = Random(1).nextBytes(stride * height)
    for (y in 0 until height) {
        bytes.fill(if (inverted) DARK else LIGHT, y * stride, y * stride + width)
    }
    for (y in 0 until side) {
        for (x in 0 until side) {
            val (tx, ty) = when (turns) {
                0 -> x to y
                1 -> side - 1 - y to x
                2 -> side - 1 - x to side - 1 - y
                else -> y to side - 1 - x
            }
            val dark = matrix.get(x / SCALE, y / SCALE) != inverted
            bytes[ty * stride + tx] = if (dark) DARK else LIGHT
        }
    }
    return Plane(bytes, stride, width, height)
}

private val LINK = "nibble://pair?v=1&pk=${"A".repeat(43)}&s=${"b".repeat(22)}&a=192.0.2.1:4000&n=PC"

class QrTest {
    @Test
    fun readsWhatItDrawsHoweverTurned() {
        for (turns in 0..3) assertEquals("turns $turns", LINK, picture(LINK, turns).decode())
    }

    @Test
    fun readsLightOnDark() {
        assertEquals(LINK, picture(LINK, inverted = true).decode())
        assertEquals(LINK, picture(LINK, turns = 1, inverted = true).decode())
    }

    @Test
    fun readsTheLongestLink() {
        val link = LINK + "x".repeat(512 - LINK.length)
        assertEquals(512, link.toByteArray().size)
        assertEquals(link, picture(link).decode())
    }

    @Test
    fun badPicturesGiveNothing() {
        assertNull(decodeQr(Random(2).nextBytes(320 * 240), 320, 320, 240))
        assertNull(decodeQr(ByteArray(320 * 240), 320, 320, 240))
        assertNull(decodeQr(ByteArray(0), 0, 0, 0))
        assertNull(decodeQr(ByteArray(10), 320, 320, 240))
        assertNull(decodeQr(ByteArray(100), 5, 10, 10))
        assertNull(decodeQr(byteArrayOf(0), 1, 1, 1))
    }
}

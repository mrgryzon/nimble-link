// SPDX-License-Identifier: GPL-3.0-or-later
package io.github.mrgryzon.nibble

import com.google.zxing.BarcodeFormat
import com.google.zxing.BinaryBitmap
import com.google.zxing.DecodeHintType
import com.google.zxing.EncodeHintType
import com.google.zxing.LuminanceSource
import com.google.zxing.PlanarYUVLuminanceSource
import com.google.zxing.ReaderException
import com.google.zxing.common.BitMatrix
import com.google.zxing.common.HybridBinarizer
import com.google.zxing.qrcode.QRCodeReader
import com.google.zxing.qrcode.QRCodeWriter
import com.google.zxing.qrcode.decoder.ErrorCorrectionLevel

/** One cell per module, with the quiet zone of 4 modules around it. */
internal fun qrMatrix(text: String): BitMatrix = QRCodeWriter().encode(
    text,
    BarcodeFormat.QR_CODE,
    0,
    0,
    mapOf(EncodeHintType.MARGIN to 4, EncodeHintType.ERROR_CORRECTION to ErrorCorrectionLevel.L),
)

/**
 * The text of a QR code in a luminance plane, or null. The code may be turned any way, and
 * light on dark as in a terminal.
 */
internal fun decodeQr(luminance: ByteArray, rowStride: Int, width: Int, height: Int): String? {
    if (width <= 0 || height <= 0 || rowStride < width || luminance.size < rowStride * height) {
        return null
    }
    val source = PlanarYUVLuminanceSource(luminance, rowStride, height, 0, 0, width, height, false)
    return decode(source) ?: decode(source.invert())
}

private fun decode(source: LuminanceSource): String? = try {
    val hints = mapOf(DecodeHintType.TRY_HARDER to true)
    QRCodeReader().decode(BinaryBitmap(HybridBinarizer(source)), hints).text
} catch (_: ReaderException) {
    null
} catch (@Suppress("TooGenericExceptionCaught") _: RuntimeException) {
    // zxing can also fail like this on a damaged picture.
    null
}

// SPDX-License-Identifier: GPL-3.0-or-later
package io.github.mrgryzon.nibble

import io.github.mrgryzon.nibble.core.ffi.ImageFormat

/*
 * Images on the clipboard (ADR 0013): the parts without Android, so that the JVM can test them.
 */

/** A larger picture is not decoded in full: at 4 bytes a pixel this is 200 MB. */
internal const val MAX_PIXELS = 50_000_000L

/** What the bytes of a picture begin like. OTHER: whatever the system may still decode. */
internal enum class SourceFormat(val carried: ImageFormat?) {
    PNG(ImageFormat.PNG),
    JPEG(ImageFormat.JPEG),
    WEBP(ImageFormat.WEBP),
    GIF(ImageFormat.GIF),
    OTHER(null),
}

private fun ByteArray.has(text: String, at: Int = 0) =
    size >= at + text.length && text.indices.all { this[at + it] == text[it].code.toByte() }

internal fun sniff(data: ByteArray): SourceFormat = when {
    data.has("\u0089PNG\r\n\u001a\n") -> SourceFormat.PNG
    data.has("\u00ff\u00d8\u00ff") -> SourceFormat.JPEG
    data.has("RIFF") && data.has("WEBP", 8) -> SourceFormat.WEBP
    data.has("GIF87a") || data.has("GIF89a") -> SourceFormat.GIF
    else -> SourceFormat.OTHER
}

internal enum class Conversion {
    /** The bytes go as they are. */
    NONE,
    PNG,
    JPEG,
}

/**
 * What to do with a picture that is to be sent. PNG is what most programs on Linux can paste, so
 * everything else becomes one, except what would lose its animation or be too much to decode.
 */
internal fun conversion(format: SourceFormat, animated: Boolean, pixels: Long) = when {
    format == SourceFormat.PNG -> Conversion.NONE
    animated && (format == SourceFormat.GIF || format == SourceFormat.WEBP) -> Conversion.NONE
    pixels > MAX_PIXELS -> withoutPng(format)
    else -> Conversion.PNG
}

/** When a PNG is not to be had, because of its size or the picture's. */
internal fun withoutPng(format: SourceFormat) =
    if (format.carried != null) Conversion.NONE else Conversion.JPEG

/**
 * Whether a URI from another app may be read: only `content://`, and never a provider of our
 * own, or another app could have us send our own files. [providerPackage] is the package that
 * serves the authority, null if it is not to be seen.
 */
internal fun mayRead(
    scheme: String?,
    authority: String?,
    providerPackage: String?,
    ownPackage: String,
): Boolean {
    // "user@authority" names the same provider.
    val name = authority?.substringAfterLast('@')
    return scheme == "content" && !name.isNullOrEmpty() && providerPackage != ownPackage &&
        name != clipsAuthority(ownPackage) && name != "$ownPackage.androidx-startup"
}

internal fun clipsAuthority(packageName: String) = "$packageName.clips"

/** The item's ID, never a name from the other device. */
internal fun imageFileName(marker: String, format: ImageFormat, sensitive: Boolean): String {
    val extension = when (format) {
        ImageFormat.PNG -> "png"
        ImageFormat.JPEG -> "jpg"
        ImageFormat.WEBP -> "webp"
        ImageFormat.GIF -> "gif"
    }
    return "$marker.${if (sensitive) "$SENSITIVE_PART." else ""}$extension"
}

internal const val SENSITIVE_PART = "secret"
internal const val TEMPORARY_SUFFIX = ".tmp"

internal fun imageMime(format: ImageFormat) = when (format) {
    ImageFormat.PNG -> "image/png"
    ImageFormat.JPEG -> "image/jpeg"
    ImageFormat.WEBP -> "image/webp"
    ImageFormat.GIF -> "image/gif"
}

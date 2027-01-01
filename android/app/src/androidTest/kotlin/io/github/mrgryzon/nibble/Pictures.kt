// SPDX-License-Identifier: GPL-3.0-or-later
package io.github.mrgryzon.nibble

import android.net.Uri
import android.util.Log
import io.github.mrgryzon.nibble.core.ffi.Content
import io.github.mrgryzon.nibble.core.ffi.ImageFormat
import io.github.mrgryzon.nibble.helper.ImageProvider
import java.io.File
import java.security.MessageDigest
import java.util.UUID
import kotlin.time.Duration.Companion.seconds
import org.junit.Assert.assertTrue

/** Another app: its activities and providers run in the test APK's process, with its uid. */
internal const val HELPER = "io.github.mrgryzon.nibble.test/io.github.mrgryzon.nibble.helper"

/** A picture that only a grant lets us read. */
internal fun theirs(name: String): Uri = Uri.parse("content://io.github.mrgryzon.nibble.test.images/$name")

/** The same without one. */
internal fun exported(name: String): Uri = Uri.parse("content://io.github.mrgryzon.nibble.test.open/$name")

internal fun png(data: ByteArray) = Content.Image(ImageFormat.PNG, data)

internal fun clipFiles() = File(context.cacheDir, "clips").list().orEmpty().toList()

/** For the report: printed by the script that runs the tests. */
internal fun measured(text: String) {
    Log.i("NibbleTest", text)
}

private fun sha256(data: ByteArray) =
    MessageDigest.getInstance("SHA-256").digest(data).joinToString("") { "%02x".format(it) }

/** Another app pastes, and gets exactly [data]. */
internal suspend fun assertPastes(data: ByteArray, mime: String = "image/png") {
    val token = UUID.randomUUID().toString()
    shell("am start -W -n $HELPER.PasteActivity --es token $token")
    var line = ""
    await("the other app to paste") {
        line = shell("logcat -d -s NibblePaste").lineSequence().firstOrNull { token in it }.orEmpty()
        line.isNotEmpty()
    }
    val expected = "$token $mime ${data.size} ${sha256(data)}"
    assertTrue("pasted something else: $line", line.endsWith(expected))
}

internal fun bytes(name: String): ByteArray = ImageProvider.bytes(name)

/** Returns once the other app's copy is on the clipboard: its window may take a moment. */
internal suspend fun copyElsewhere(uri: Uri, sensitive: Boolean = false) {
    val before = readClipboard()?.description?.timestamp
    val extra = if (sensitive) " --ez sensitive true" else ""
    shell("am start -W -n $HELPER.CopyActivity --es uri $uri$extra")
    val copied = until(20.seconds) {
        val clip = readClipboard()
        clip?.getItemAt(0)?.uri == uri && clip.description.timestamp != before
    }
    assertTrue("the other app has not copied", copied)
}

internal fun shareElsewhere(uri: Uri) {
    // Without -W: on Android 11 it waits for ever if the window it opens closes before it is drawn.
    shell("am start -n $HELPER.ShareActivity --es uri $uri")
}

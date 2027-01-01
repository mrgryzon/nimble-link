// SPDX-License-Identifier: GPL-3.0-or-later
package io.github.mrgryzon.nibble

import android.annotation.SuppressLint
import android.content.ClipData
import android.content.ClipDescription
import android.content.ClipboardManager
import android.content.Context
import android.os.PersistableBundle
import android.util.Log
import androidx.core.content.FileProvider
import io.github.mrgryzon.nibble.core.ffi.Content
import io.github.mrgryzon.nibble.core.ffi.ItemId
import io.github.mrgryzon.nibble.core.ffi.RemoteClip
import java.io.IOException
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.MainScope
import kotlinx.coroutines.launch
import kotlinx.coroutines.sync.Mutex
import kotlinx.coroutines.sync.withLock
import kotlinx.coroutines.withContext

private const val TAG = "NibbleClip"

private fun String.encodedSize() = encodeToByteArray().size

/**
 * Puts received clips on the clipboard and clears them when their time is up. Main thread only,
 * except for writing the file of a picture ([ImageFiles]), which the clipboard then names by a
 * `content://` URI of our own provider.
 *
 * Writing works from the background. The text goes through Binder, which takes less than the
 * 1 MiB a sender may send: on the API 37 emulator about 1 039 000 bytes of UTF-8 (ASCII,
 * Cyrillic and emoji alike), and less while the system server has other large calls to take
 * (about 800 000 seen right after other large writes). A longer text is not written, and the
 * clipboard keeps what it had.
 *
 * Clearing (docs/protocol/05 §5.8) needs to see that the clipboard still holds the item, and an
 * app without window focus can see nothing. So a clip can outlive its time until the app is
 * opened (or, on Android 13 and newer, until the system clears the clipboard after about an
 * hour). It is not cleared at all if sync is turned off before its time, or the process ends
 * before the app is opened. It is never cleared blindly: the user may have copied something else.
 */
internal class ClipboardWriter(private val context: Context) {
    private val files = ImageFiles.of(context)
    private val scope = MainScope()

    /** Pictures are written one after the other, in the order they arrived. */
    private val writing = Mutex()

    /** Counts what arrived: only the newest may still be put on the clipboard. */
    private var newest = 0

    private val clipboard = context.getSystemService(ClipboardManager::class.java)
    private val label = context.getString(R.string.app_name)

    /** Says which item a clip of ours is (on Linux: `application/x-nibble-origin`). */
    private val markerKey = markerKey(context)

    /** The marker of the newest item that was due to be cleared while we could not look. */
    var due: String? = null
        private set

    /** The marker of the clip we wrote last, if it is sensitive. */
    private var sensitive: String? = null

    /** [wanted] is asked again when a picture has been written: sync may be off by then. */
    fun write(clip: RemoteClip, wanted: () -> Boolean) {
        if (!wanted()) return
        val number = ++newest
        when (val content = clip.content) {
            is Content.Text -> {
                val data = ClipData.newPlainText(label, content.text)
                if (put(clip, data, content.text::encodedSize)) files.keepOnly(null)
            }
            is Content.Image -> scope.launch {
                writing.withLock { writeImage(clip, content) { number == newest && wanted() } }
            }
        }
    }

    private suspend fun writeImage(clip: RemoteClip, image: Content.Image, current: () -> Boolean) {
        if (!current()) return
        val marker = marker(clip.id)
        val name = imageFileName(marker, image.format, clip.sensitive)
        val file = try {
            withContext(Dispatchers.IO) { files.write(name, image.data) }
        } catch (e: IOException) {
            Log.w(TAG, "cannot store item $marker (${image.data.size} bytes): ${e.javaClass.simpleName}")
            if (current()) previousIsDue()
            return
        }
        if (!current()) {
            file.delete()
            return
        }
        val uri = FileProvider.getUriForFile(context, clipsAuthority(context.packageName), file)
        val data = ClipData(label, arrayOf(imageMime(image.format)), ClipData.Item(uri))
        if (put(clip, data) { image.data.size }) files.keepOnly(file) else file.delete()
    }

    // The two system keys are plain strings, which older systems ignore.
    @SuppressLint("InlinedApi")
    private fun put(clip: RemoteClip, data: ClipData, size: () -> Int): Boolean {
        val marker = marker(clip.id)
        data.description.extras = PersistableBundle().apply {
            putBoolean(ClipDescription.EXTRA_IS_REMOTE_DEVICE, true)
            if (clip.sensitive) putBoolean(ClipDescription.EXTRA_IS_SENSITIVE, true)
            putString(markerKey, marker)
        }
        try {
            clipboard.setPrimaryClip(data)
            AutoMode.ownWrite()
            due = null
            sensitive = marker.takeIf { clip.sensitive }
            return true
        } catch (e: RuntimeException) {
            // Not the message: it must not be able to hold any of the content.
            Log.w(TAG, "cannot write item $marker (${size()} bytes): ${e.javaClass.simpleName}")
            previousIsDue()
            return false
        }
    }

    /** The core counts the time of the newest item only, so nobody clears the one before. */
    private fun previousIsDue() {
        sensitive?.let {
            due = it
            files.delete(it)
            clearDue()
        }
    }

    /** Sync is turned off: nothing that waits is written, and no password stays in a file. */
    fun stop() {
        newest++
        files.forgetSensitive()
    }

    /** The time of item [id] is up. */
    fun clear(id: ItemId) {
        due = marker(id)
        // The file goes now, also if the clipboard cannot be looked at yet.
        files.delete(marker(id))
        clearDue()
    }

    /**
     * Also to be called when a window of ours gets the focus. Only the description is read: that
     * does not touch the text and shows no "pasted from your clipboard" message. (This is why
     * `ClearClip.matches`, which needs the text, is not used.)
     */
    fun clearDue() {
        val marker = due ?: return
        // Null: we may not look (no focus), or there is nothing. Look again later.
        val description = clipboard.primaryClipDescription ?: return
        due = null
        if (description.extras?.getString(markerKey) != marker) return
        clipboard.clearPrimaryClip()
        files.keepOnly(null)
    }

    private fun marker(id: ItemId) = "${id.origin}.${id.counter}"
}

// SPDX-License-Identifier: GPL-3.0-or-later
package io.github.mrgryzon.nibble

import android.content.Context
import java.io.File
import java.io.IOException

/**
 * The files behind received images on the clipboard. Only the one of the clip that is there now
 * is kept, and nothing of it is in the gallery or in shared storage.
 */
internal class ImageFiles(private val dir: File) {
    /** Written under another name first, so that no reader sees half a file. */
    fun write(name: String, data: ByteArray): File {
        if (!dir.isDirectory && !dir.mkdirs()) throw IOException("no folder")
        val temporary = File(dir, name + TEMPORARY_SUFFIX)
        val file = File(dir, name)
        try {
            temporary.writeBytes(data)
            if (!temporary.renameTo(file)) throw IOException("cannot rename")
        } finally {
            temporary.delete()
        }
        return file
    }

    /**
     * Deletes all but [file], which is what the clipboard holds now. Not what is being written
     * at this moment.
     */
    fun keepOnly(file: File?) = delete { it != file?.name && !it.endsWith(TEMPORARY_SUFFIX) }

    /** Deletes the file of the item with this marker. */
    fun delete(marker: String) = delete { it.startsWith("$marker.") }

    fun forgetSensitive() = delete { it.contains(".$SENSITIVE_PART.") }

    /**
     * At the start of the service, when the clipboard cannot be looked at: the newest file may
     * still be on it, but a sensitive one has had its time.
     */
    fun cleanAtStart() {
        val newest = dir.listFiles().orEmpty()
            .filterNot { it.name.endsWith(TEMPORARY_SUFFIX) || ".$SENSITIVE_PART." in it.name }
            .maxByOrNull { it.lastModified() }
        // With what a process that died has left half written.
        delete { it != newest?.name }
    }

    private fun delete(which: (String) -> Boolean) {
        dir.listFiles().orEmpty().filter { which(it.name) }.forEach { it.delete() }
    }

    companion object {
        /** The only folder `res/xml/clip_paths.xml` lets the provider serve. */
        fun of(context: Context) = ImageFiles(File(context.cacheDir, "clips"))
    }
}

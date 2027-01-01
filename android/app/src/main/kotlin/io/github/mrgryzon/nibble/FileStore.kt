// SPDX-License-Identifier: GPL-3.0-or-later
package io.github.mrgryzon.nibble

import android.content.ContentValues
import android.content.Context
import android.content.Intent
import android.net.Uri
import android.os.Bundle
import android.os.Environment
import android.os.ParcelFileDescriptor
import android.os.StatFs
import android.os.storage.StorageManager
import android.provider.DocumentsContract
import android.provider.DocumentsContract.Document
import android.provider.MediaStore
import android.provider.MediaStore.MediaColumns
import android.system.ErrnoException
import android.system.Os
import android.system.OsConstants
import android.util.Log
import android.webkit.MimeTypeMap
import io.github.mrgryzon.nibble.core.ffi.FileFolder
import io.github.mrgryzon.nibble.core.ffi.FileStorage
import io.github.mrgryzon.nibble.core.ffi.PartialFile
import io.github.mrgryzon.nibble.core.ffi.StorageException
import io.github.mrgryzon.nibble.core.ffi.storedFileName
import java.io.FileNotFoundException

private const val TAG = "NibbleFiles"
private const val BINARY = "application/octet-stream"
private const val MAX_TRIES = 1000u

/*
 * Where received files go (docs/protocol/11 §11.6, ADR 0016 "Storing on Android"). A file is
 * written under the core's own name, which is hidden, and gets its real name by one rename in the
 * provider, which numbers a taken name and never replaces a file.
 */

/** Runs a file access; only the kind of a failure is kept, because a message can hold a name. */
internal inline fun <T> access(block: () -> T): T = try {
    block()
} catch (e: StorageException) {
    throw e
} catch (e: ErrnoException) {
    throw storageError(e)
} catch (e: FileNotFoundException) {
    throw StorageException.Missing()
} catch (e: SecurityException) {
    throw StorageException.Denied()
} catch (@Suppress("TooGenericExceptionCaught") e: Exception) {
    // IOException, or whatever a provider throws.
    throw (e.cause as? ErrnoException)?.let(::storageError) ?: failed(e)
}

internal fun storageError(e: ErrnoException) = when (e.errno) {
    OsConstants.ENOSPC, OsConstants.EDQUOT -> StorageException.Full()
    OsConstants.ENOENT -> StorageException.Missing()
    OsConstants.EACCES, OsConstants.EPERM, OsConstants.EROFS -> StorageException.Denied()
    else -> failed(e)
}

private fun failed(e: Exception): StorageException {
    Log.w(TAG, "file access failed: ${e.javaClass.simpleName}")
    return StorageException.Failed()
}

private fun mimeOf(name: String) = MimeTypeMap.getSingleton()
    .getMimeTypeFromExtension(name.substringAfterLast('.', "").lowercase()) ?: BINARY

internal class AndroidStorage(private val context: Context) : FileStorage {
    override fun defaultFolder() = DEFAULT_FOLDER

    override fun openFolder(folder: String): FileFolder = access {
        if (folder == DEFAULT_FOLDER) MediaFolder(context) else TreeFolder.open(context, Uri.parse(folder))
    }
}

/** An open unfinished file; [name] gives it its name and returns the one it got. */
private class OpenPartial(
    private val pfd: ParcelFileDescriptor,
    private val name: (String) -> String,
) : PartialFile {
    override fun size() = access { Os.fstat(pfd.fileDescriptor).st_size.toULong() }

    override fun readAt(offset: ULong, max: UInt) =
        access { readAt(pfd, offset.toLong(), max.toInt()) }

    override fun writeAt(offset: ULong, data: ByteArray) = access {
        var done = 0
        while (done < data.size) {
            done += Os.pwrite(
                pfd.fileDescriptor,
                data,
                done,
                data.size - done,
                offset.toLong() + done,
            )
        }
    }

    override fun finish(name: String) = access {
        Os.fsync(pfd.fileDescriptor)
        this.name(name)
    }

    override fun release() = access { pfd.close() }
}

/** Up to [max] bytes from [offset]; empty at the end. */
internal fun readAt(pfd: ParcelFileDescriptor, offset: Long, max: Int): ByteArray {
    val buffer = ByteArray(max)
    var done = 0
    while (done < max) {
        val n = Os.pread(pfd.fileDescriptor, buffer, done, max - done, offset + done)
        if (n <= 0) break
        done += n
    }
    return if (done == max) buffer else buffer.copyOf(done)
}

/**
 * Gives a finished file its name with [rename], which returns the name the provider chose. Once a
 * rename has worked the file is there, so nothing after it fails.
 */
private fun nameFile(name: String, rename: (String) -> String): String {
    var limit = 0
    var number = 0u
    var got: String? = null
    while (number < MAX_TRIES) {
        val wanted = storedFileName(name, number, NAME_LIMITS[limit].toUInt())
        val now = try {
            rename(wanted)
        } catch (e: RuntimeException) {
            // How the providers say that a name is too long for them.
            if (e is SecurityException) throw e
            if (++limit < NAME_LIMITS.size) continue
            return got ?: throw StorageException.NoSafeName()
        }
        got = now
        if (keepsExtension(now, wanted)) return now
        number++
    }
    return got ?: throw StorageException.NoSafeName()
}

private fun freeAt(path: String) = StatFs(path).availableBytes.toULong()

/** [DEFAULT_FOLDER]: MediaStore items of our own, pending until they are complete. */
private class MediaFolder(context: Context) : FileFolder {
    private val resolver = context.contentResolver
    private val items = MediaStore.Downloads.getContentUri(MediaStore.VOLUME_EXTERNAL_PRIMARY)

    /**
     * The name of [partial] there, without the dot in front: Android 11 puts a "_" before it. A
     * pending item is hidden anyway.
     */
    private fun own(partial: String): String {
        if (!isPartialName(partial)) throw StorageException.Failed()
        return partial.removePrefix(".")
    }

    /** Our pending items with this name. MediaStore shows an app only its own. */
    private fun find(name: String): List<Uri> {
        val query = Bundle().apply {
            putString(
                "android:query-arg-sql-selection",
                "${MediaColumns.RELATIVE_PATH}=? AND ${MediaColumns.DISPLAY_NAME}=?",
            )
            putStringArray(
                "android:query-arg-sql-selection-args",
                arrayOf("$DEFAULT_FOLDER/", name),
            )
            putInt(MediaStore.QUERY_ARG_MATCH_PENDING, MediaStore.MATCH_INCLUDE)
        }
        val cursor = resolver.query(items, arrayOf(MediaColumns._ID), query, null)
            ?: throw StorageException.Failed()
        return cursor.use {
            buildList { while (it.moveToNext()) add(Uri.withAppendedPath(items, it.getString(0))) }
        }
    }

    private fun displayName(item: Uri): String {
        val query = Bundle().apply {
            putInt(MediaStore.QUERY_ARG_MATCH_PENDING, MediaStore.MATCH_INCLUDE)
        }
        return resolver.query(item, arrayOf(MediaColumns.DISPLAY_NAME), query, null)?.use {
            if (it.moveToFirst()) it.getString(0) else null
        } ?: throw StorageException.Missing()
    }

    private fun open(item: Uri): PartialFile {
        val pfd = resolver.openFileDescriptor(item, "rw") ?: throw StorageException.Failed()
        return OpenPartial(pfd) { name ->
            nameFile(name) { wanted ->
                val values = ContentValues().apply {
                    put(MediaColumns.DISPLAY_NAME, wanted)
                    put(MediaColumns.MIME_TYPE, mimeOf(wanted))
                    put(MediaColumns.IS_PENDING, 0)
                }
                if (resolver.update(item, values, null, null) != 1) throw StorageException.Missing()
                // After the update the file is there, whatever the query says.
                runCatching { displayName(item) }.getOrDefault(wanted)
            }
        }
    }

    override fun create(partial: String): PartialFile = access {
        val name = own(partial)
        // An insert under the name of a pending item of ours would take its place.
        if (find(name).isNotEmpty()) throw StorageException.Failed()
        val values = ContentValues().apply {
            put(MediaColumns.DISPLAY_NAME, name)
            put(MediaColumns.RELATIVE_PATH, "$DEFAULT_FOLDER/")
            put(MediaColumns.MIME_TYPE, BINARY)
            put(MediaColumns.IS_PENDING, 1)
        }
        val item = resolver.insert(items, values) ?: throw StorageException.Failed()
        try {
            // Under another name it would not be found again.
            if (displayName(item) != name) throw StorageException.Failed()
            open(item)
        } catch (@Suppress("TooGenericExceptionCaught") e: Exception) {
            resolver.delete(item, null, null)
            throw e
        }
    }

    override fun reopen(partial: String): PartialFile = access {
        open(find(own(partial)).singleOrNull() ?: throw StorageException.Missing())
    }

    override fun delete(partial: String) = access {
        find(own(partial)).forEach { resolver.delete(it, null, null) }
    }

    override fun freeSpace() = access {
        @Suppress("DEPRECATION") // Only asked for its size.
        freeAt(Environment.getExternalStorageDirectory().path)
    }
}

/** A folder the user picked: documents of the system's storage provider, under a tree grant. */
private class TreeFolder private constructor(
    private val context: Context,
    private val tree: Uri,
    private val id: String,
) : FileFolder {
    private val resolver = context.contentResolver

    private fun document(name: String) =
        DocumentsContract.buildDocumentUriUsingTree(tree, childId(id, name))

    private fun displayName(document: Uri): String? =
        resolver.query(document, arrayOf(Document.COLUMN_DISPLAY_NAME), null, null, null)?.use {
            if (it.moveToFirst()) it.getString(0) else null
        }

    /** The provider throws for a document that is not there. */
    private fun find(partial: String): Uri? {
        if (!isPartialName(partial)) throw StorageException.Failed()
        val document = document(partial)
        val name = try {
            displayName(document)
        } catch (e: SecurityException) {
            throw e
        } catch (_: RuntimeException) {
            null
        }
        return document.takeIf { name == partial }
    }

    private fun open(document: Uri): PartialFile {
        val pfd = resolver.openFileDescriptor(document, "rw") ?: throw StorageException.Failed()
        var now = document
        return OpenPartial(pfd) { name ->
            nameFile(name) { wanted ->
                now = DocumentsContract.renameDocument(resolver, now, wanted) ?: now
                runCatching { displayName(now) }.getOrNull() ?: wanted
            }
        }
    }

    override fun create(partial: String): PartialFile = access {
        if (find(partial) != null) throw StorageException.Failed()
        val document = DocumentsContract.createDocument(resolver, document(""), BINARY, partial)
            ?: throw StorageException.Failed()
        try {
            if (displayName(document) != partial) throw StorageException.Failed()
            open(document)
        } catch (@Suppress("TooGenericExceptionCaught") e: Exception) {
            DocumentsContract.deleteDocument(resolver, document)
            throw e
        }
    }

    override fun reopen(partial: String): PartialFile =
        access { open(find(partial) ?: throw StorageException.Missing()) }

    override fun delete(partial: String) = access {
        find(partial)?.let { DocumentsContract.deleteDocument(resolver, it) }
        Unit
    }

    override fun freeSpace() = access {
        val volume = id.substringBefore(':')
        val volumes = context.getSystemService(StorageManager::class.java).storageVolumes
        val found = volumes.find {
            if (volume == "primary") it.isPrimary else it.uuid.equals(volume, ignoreCase = true)
        }
        freeAt(found?.directory?.path ?: throw StorageException.Missing())
    }

    companion object {
        /** Missing if the folder has gone, Denied if the grant has, or for another provider. */
        fun open(context: Context, tree: Uri): TreeFolder {
            if (tree.scheme != "content" || tree.authority != STORAGE_PROVIDER) {
                throw StorageException.Denied()
            }
            val granted = context.contentResolver.persistedUriPermissions
                .any { it.uri == tree && it.isWritePermission }
            if (!granted) throw StorageException.Denied()
            val id = DocumentsContract.getTreeDocumentId(tree)
            val folder = TreeFolder(context, tree, id)
            val type = try {
                context.contentResolver.query(
                    DocumentsContract.buildDocumentUriUsingTree(tree, id),
                    arrayOf(Document.COLUMN_MIME_TYPE),
                    null,
                    null,
                    null,
                )?.use { if (it.moveToFirst()) it.getString(0) else null }
            } catch (e: SecurityException) {
                throw e
            } catch (_: RuntimeException) {
                null
            }
            if (type != Document.MIME_TYPE_DIR) throw StorageException.Missing()
            return folder
        }
    }
}

/** What "Open folder" starts: the system's file manager, never a file. */
internal fun openFolderIntent(folder: String): Intent {
    val id = if (folder == DEFAULT_FOLDER) {
        "primary:$DEFAULT_FOLDER"
    } else {
        DocumentsContract.getTreeDocumentId(Uri.parse(folder))
    }
    return Intent(Intent.ACTION_VIEW)
        .setDataAndType(
            DocumentsContract.buildDocumentUri(STORAGE_PROVIDER, id),
            Document.MIME_TYPE_DIR,
        )
        .addFlags(Intent.FLAG_ACTIVITY_NEW_TASK)
}

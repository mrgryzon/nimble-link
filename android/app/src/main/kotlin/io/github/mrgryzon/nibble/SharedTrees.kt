// SPDX-License-Identifier: GPL-3.0-or-later
package io.github.mrgryzon.nibble

import android.content.Context
import android.database.Cursor
import android.net.Uri
import android.provider.DocumentsContract
import android.provider.DocumentsContract.Document
import android.system.Os
import android.system.OsConstants
import io.github.mrgryzon.nibble.core.ffi.FolderBlock
import io.github.mrgryzon.nibble.core.ffi.FolderEntry
import io.github.mrgryzon.nibble.core.ffi.FolderReader
import io.github.mrgryzon.nibble.core.ffi.FolderSharing
import io.github.mrgryzon.nibble.core.ffi.OpenFile
import io.github.mrgryzon.nibble.core.ffi.ShareException
import io.github.mrgryzon.nibble.core.ffi.SharedRoot
import io.github.mrgryzon.nibble.core.ffi.StorageException

/** Entries handed to the core at once. */
private const val BLOCK = 128

/** As many listed names as are remembered: two of the largest lists. */
private const val REMEMBERED = 20_000

private val COLUMNS = arrayOf(
    Document.COLUMN_DOCUMENT_ID,
    Document.COLUMN_DISPLAY_NAME,
    Document.COLUMN_MIME_TYPE,
    Document.COLUMN_FLAGS,
    Document.COLUMN_SIZE,
    Document.COLUMN_LAST_MODIFIED,
)

private class Doc(
    val id: String,
    val name: String,
    val folder: Boolean,
    val virtual: Boolean,
    val size: Long,
    val modified: Long,
)

/** The row the cursor is at; null if it lacks what is needed. */
private fun Cursor.doc(): Doc? {
    val id = getString(0) ?: return null
    val name = getString(1) ?: return null
    val type = getString(2) ?: return null
    return Doc(
        id,
        name,
        folder = type == Document.MIME_TYPE_DIR,
        virtual = getInt(3) and Document.FLAG_VIRTUAL_DOCUMENT != 0,
        size = getLong(4).coerceAtLeast(0),
        modified = getLong(5),
    )
}

/**
 * Shared folders: trees of the system's storage provider that the user picked, with a read
 * permission that lasts (ADR 0016, "Sharing from Android").
 *
 * Every call starts at the tree and goes down one name at a time. A name leads somewhere only if
 * the provider has listed it exactly so: the file system also finds other spellings (`SUB` for
 * `sub`, and on some, names with unseen characters for hidden ones), so no document ID is made
 * up here. The ID that a listing gave is remembered, and that document is asked anew; else the
 * folder is listed again. What is hidden or not a real file is neither listed nor opened.
 */
internal class SharedTrees(private val context: Context) : FolderSharing {
    private val resolver = context.contentResolver

    /** (folder's document ID, name) to the document ID a listing gave for it. */
    private val listed = object : LinkedHashMap<Pair<String, String>, String>(16, 0.75f, true) {
        override fun removeEldestEntry(eldest: Map.Entry<Pair<String, String>, String>) =
            size > REMEMBERED
    }

    private fun remember(folder: String, doc: Doc) =
        synchronized(listed) { listed[folder to doc.name] = doc.id }

    override fun resolve(folder: String): SharedRoot {
        val tree = Uri.parse(folder)
        if (!isStorageTree(tree)) throw ShareException.Unsupported()
        return try {
            when (unsharable(DocumentsContract.getTreeDocumentId(tree))) {
                Unsharable.ROOT -> throw ShareException.Root()
                Unsharable.HIDDEN -> throw ShareException.Hidden()
                null -> SharedRoot(folder, root(tree).name)
            }
        } catch (e: ShareException) {
            throw e
        } catch (@Suppress("TooGenericExceptionCaught") _: Exception) {
            throw ShareException.Missing()
        }
    }

    override fun list(location: String, path: List<String>): FolderReader = access {
        val tree = Uri.parse(location)
        val folder = find(tree, path)
        if (!folder.folder) throw StorageException.WrongKind()
        Reader(children(tree, folder.id)) { remember(folder.id, it) }
    }

    override fun `open`(location: String, path: List<String>): OpenFile = access {
        val tree = Uri.parse(location)
        val file = find(tree, path)
        if (file.folder || file.virtual) throw StorageException.WrongKind()
        val document = DocumentsContract.buildDocumentUriUsingTree(tree, file.id)
        val pfd = resolver.openFileDescriptor(document, "r") ?: throw StorageException.Failed()
        if (!OsConstants.S_ISREG(Os.fstat(pfd.fileDescriptor).st_mode)) {
            pfd.close()
            throw StorageException.WrongKind()
        }
        OpenedFile(pfd, file.name)
    }

    /** Is the folder there, and may we still read it? */
    fun available(location: String): Boolean = runCatching { root(Uri.parse(location)) }.isSuccess

    private fun isStorageTree(tree: Uri) =
        tree.scheme == "content" && tree.authority == STORAGE_PROVIDER &&
            DocumentsContract.isTreeUri(tree)

    /** The shared folder as it is now. */
    private fun root(tree: Uri): Doc {
        if (!isStorageTree(tree)) throw StorageException.Denied()
        if (resolver.persistedUriPermissions.none { it.uri == tree && it.isReadPermission }) {
            throw StorageException.Denied()
        }
        val id = DocumentsContract.getTreeDocumentId(tree)
        if (unsharable(id) != null) throw StorageException.Denied()
        return ask(tree, id)?.takeIf { it.folder } ?: throw StorageException.Missing()
    }

    /** The document [id] as it is now; the provider refuses one that is not below the tree. */
    private fun ask(tree: Uri, id: String): Doc? {
        val document = DocumentsContract.buildDocumentUriUsingTree(tree, id)
        return resolver.query(document, COLUMNS, null, null, null)
            ?.use { if (it.moveToFirst()) it.doc() else null }
    }

    /** The one called exactly [name] in [folder]. */
    private fun child(tree: Uri, folder: Doc, name: String): Doc? {
        val id = synchronized(listed) { listed[folder.id to name] }
        // It may be gone, which some providers say by throwing.
        val known = id?.let { runCatching { ask(tree, it) }.getOrNull() }
        if (known?.name == name) return known
        return children(tree, folder.id).use { cursor ->
            var found: Doc? = null
            while (found == null && cursor.moveToNext()) {
                if (cursor.getString(1) == name) found = cursor.doc()
            }
            found?.also { remember(folder.id, it) }
        }
    }

    private fun children(tree: Uri, id: String): Cursor = resolver.query(
        DocumentsContract.buildChildDocumentsUriUsingTree(tree, id),
        COLUMNS,
        null,
        null,
        null,
    ) ?: throw StorageException.Missing()

    /** What is at [path] below the tree. */
    private fun find(tree: Uri, path: List<String>): Doc {
        // The core has checked them; this is the last place to be sure.
        if (!path.all(::isSharedName)) throw StorageException.Missing()
        return path.fold(root(tree)) { folder, name ->
            if (!folder.folder) throw StorageException.WrongKind()
            child(tree, folder, name) ?: throw StorageException.Missing()
        }
    }

    private class Reader(
        private val cursor: Cursor,
        private val seen: (Doc) -> Unit,
    ) : FolderReader {
        @Synchronized
        override fun nextBlock(): FolderBlock? = access {
            val entries = ArrayList<FolderEntry>(BLOCK)
            var read = 0
            while (read < BLOCK && cursor.moveToNext()) {
                read++
                val doc = cursor.doc() ?: continue
                // Hidden names stay here; the core counts the others that cannot be sent.
                if (doc.name.startsWith('.') || doc.virtual) continue
                seen(doc)
                entries += FolderEntry(
                    doc.name,
                    doc.folder,
                    if (doc.folder) 0uL else doc.size.toULong(),
                    doc.modified,
                )
            }
            if (read == 0) null else FolderBlock(entries, 0u)
        }

        @Synchronized
        override fun release() = cursor.close()
    }
}

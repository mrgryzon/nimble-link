// SPDX-License-Identifier: GPL-3.0-or-later
package io.github.mrgryzon.nibble

import io.github.mrgryzon.nibble.core.ffi.FileFolder
import io.github.mrgryzon.nibble.core.ffi.StorageException
import java.util.UUID
import kotlinx.coroutines.runBlocking
import org.junit.Assert.assertArrayEquals
import org.junit.Assert.assertEquals
import org.junit.Assert.assertThrows
import org.junit.Assert.assertTrue
import org.junit.Test

/** What the two kinds of folder really do with names (docs/protocol/11 §11.6). */
class FileStoreTest {
    private val run = UUID.randomUUID().toString().take(8)
    private val tag = UUID.randomUUID().toString().replace("-", "")
    private fun partial(n: Int = 0) = ".nibble-$tag-$n.part"

    private fun FileFolder.store(name: String, text: String): String {
        val file = create(partial())
        file.writeAt(0u, text.toByteArray())
        return file.finish(name).also { file.release() }
    }

    private fun check(folder: FileFolder, path: String) {
        fun read(name: String) = content(path, name)
        fun listed() = names(path).filter { run in it || tag in it }

        assertTrue(folder.freeSpace() > (1uL shl 20))

        // Unfinished: under the core's name only, readable and writable at any place.
        val file = folder.create(partial())
        file.writeAt(3u, "def".toByteArray())
        file.writeAt(0u, "abc".toByteArray())
        assertEquals(6uL, file.size())
        assertArrayEquals("cde".toByteArray(), file.readAt(2u, 3u))
        assertArrayEquals(ByteArray(0), file.readAt(6u, 3u))
        file.release()
        assertTrue(listed().toString(), listed().single().run { startsWith(".") && partial().drop(1) in this })
        // Found again, and not made twice.
        assertThrows(StorageException::class.java) { folder.create(partial()) }
        val again = folder.reopen(partial())
        assertEquals("a-$run.txt", again.finish("a-$run.txt"))
        again.release()
        assertEquals("abcdef", read("a-$run.txt"))
        assertThrows(StorageException.Missing::class.java) { folder.reopen(partial()) }

        // A taken name gets a number before its extension, whatever the case of the letters.
        assertEquals("a-$run (1).txt", folder.store("a-$run.txt", "two"))
        assertEquals("a-$run (2).txt", folder.store("A-$run.TXT", "three").lowercase())
        assertEquals("abcdef", read("a-$run.txt"))
        // Also an extension that Android does not know.
        assertEquals("b-$run.nibblex", folder.store("b-$run.nibblex", "one"))
        val second = folder.store("b-$run.nibblex", "two")
        assertEquals("b-$run (1).nibblex", second)
        assertEquals("one", read("b-$run.nibblex"))
        assertEquals("two", read(second))
        // Not hidden.
        assertEquals("_.hidden-$run", folder.store(".hidden-$run", "h"))

        // A file that another app made is not replaced either.
        sh("echo theirs > \"$path/shell-$run.txt\"")
        val beside = folder.store("shell-$run.txt", "ours")
        assertEquals("shell-$run (1).txt", beside)
        assertEquals("theirs\n", read("shell-$run.txt"))
        sh("mkdir \"$path/dir-$run\"")
        assertEquals("dir-$run (1)", folder.store("dir-$run", "d"))

        // Too long for a number: cut, with its extension.
        val long = "$run-" + "x".repeat(240) + ".pdf"
        val first = folder.store(long, "1")
        val numbered = folder.store(long, "2")
        for (name in listOf(first, numbered)) {
            assertTrue(name, name.endsWith(".pdf") && name.toByteArray().size <= 255)
            assertTrue(exists(path, name))
        }
        assertEquals("1", read(first))
        assertEquals("2", read(numbered))
        // What the provider rewrites is reported as it is stored.
        val odd = folder.store("w-$run:*?.txt", "w")
        assertEquals("w", read(odd))
        assertEquals("w-${run}___.txt", odd)

        // Deleting goes by the exact name, and only the core's names.
        folder.create(partial(1)).release()
        folder.create(partial(2)).release()
        folder.delete(partial(1))
        folder.delete(partial(1))
        assertThrows(StorageException.Missing::class.java) { folder.reopen(partial(1)) }
        folder.reopen(partial(2)).release()
        folder.delete(partial(2))
        assertTrue(listed().none { it.startsWith(".") })
        assertThrows(StorageException::class.java) { folder.create("c-$run") }
        assertThrows(StorageException::class.java) { folder.delete("a-$run.txt") }
        assertTrue(exists(path, "a-$run.txt"))
    }

    private fun remove(path: String) {
        names(path).filter { run in it || tag in it }.forEach { sh("rm -rf \"$path/$it\"") }
    }

    @Test
    fun theDefaultFolderThroughMediaStore() {
        try {
            check(AndroidStorage(context).openFolder(DEFAULT_FOLDER), RECEIVED)
        } finally {
            remove(RECEIVED)
        }
    }

    @Test
    fun aPickedFolderThroughTheStorageAccessFramework() = runBlocking {
        val tree = pickFolder("nibble-$run")
        try {
            check(AndroidStorage(context).openFolder(tree.toString()), "$SHARED/Documents/nibble-$run")
        } finally {
            sh("rm -rf $SHARED/Documents/nibble-$run")
        }
    }

    @Test
    fun aFolderWithoutAGrantOrOfAnotherProviderIsRefused() {
        val storage = AndroidStorage(context)
        for (folder in listOf(
            "content://$STORAGE_PROVIDER/tree/primary%3ADocuments",
            "content://io.github.mrgryzon.nibble.test.images/tree/x",
            "/storage/emulated/0/Documents",
        )) {
            assertThrows(StorageException.Denied::class.java) { storage.openFolder(folder) }
        }
    }
}

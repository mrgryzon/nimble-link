// SPDX-License-Identifier: GPL-3.0-or-later
package io.github.mrgryzon.nibble.core

import io.github.mrgryzon.nibble.core.ffi.AdvertisedInstance
import io.github.mrgryzon.nibble.core.ffi.CallbackException
import io.github.mrgryzon.nibble.core.ffi.FileFolder
import io.github.mrgryzon.nibble.core.ffi.FolderReader
import io.github.mrgryzon.nibble.core.ffi.FolderSharing
import io.github.mrgryzon.nibble.core.ffi.ShareException
import io.github.mrgryzon.nibble.core.ffi.SharedRoot
import io.github.mrgryzon.nibble.core.ffi.FileSource
import io.github.mrgryzon.nibble.core.ffi.FileStorage
import io.github.mrgryzon.nibble.core.ffi.LocalInterface
import io.github.mrgryzon.nibble.core.ffi.OpenFile
import io.github.mrgryzon.nibble.core.ffi.PairingAdvertisement
import io.github.mrgryzon.nibble.core.ffi.PartialFile
import io.github.mrgryzon.nibble.core.ffi.PlatformHooks
import io.github.mrgryzon.nibble.core.ffi.SecretStore
import io.github.mrgryzon.nibble.core.ffi.StorageException

/** Hooks that do nothing: every interface counts as local, and nothing is advertised. */
object NoHooks : PlatformHooks {
    override fun wantsBindSocket() = false

    override fun bindSocket(fd: Int) = true

    override fun setDiscoveryAdvertisement(instance: AdvertisedInstance?) = Unit

    override fun setDiscoveryBrowsing(on: Boolean) = Unit

    override fun setPairingAdvertisement(advertisement: PairingAdvertisement?) = Unit

    override fun setPairingBrowsing(on: Boolean) = Unit

    override fun localInterfaces(): List<LocalInterface>? = null
}

/*
 * The generated glue handles an `Exception`, but not an `Error` (for example `TODO()` or a
 * failed assertion): Rust would read that as success. These turn every failure into one that
 * Rust sees. The cause is dropped, since its text could hold a secret.
 */
private inline fun <T> guarded(block: () -> T): T = try {
    block()
} catch (@Suppress("TooGenericExceptionCaught") _: Throwable) {
    throw CallbackException.Failed()
}

// File callbacks say why; anything else is a plain failure.
private inline fun <T> stored(block: () -> T): T = try {
    block()
} catch (e: StorageException) {
    throw e
} catch (@Suppress("TooGenericExceptionCaught") _: Throwable) {
    throw StorageException.Failed()
}

internal class GuardedStorage(private val inner: FileStorage) : FileStorage {
    override fun defaultFolder() = stored { inner.defaultFolder() }

    override fun openFolder(folder: String): FileFolder =
        stored { GuardedFolder(inner.openFolder(folder)) }
}

private class GuardedFolder(private val inner: FileFolder) : FileFolder {
    override fun create(partial: String): PartialFile = stored { GuardedPartial(inner.create(partial)) }

    override fun reopen(partial: String): PartialFile = stored { GuardedPartial(inner.reopen(partial)) }

    override fun delete(partial: String) = stored { inner.delete(partial) }

    override fun freeSpace() = stored { inner.freeSpace() }
}

private class GuardedPartial(private val inner: PartialFile) : PartialFile {
    override fun size() = stored { inner.size() }

    override fun readAt(offset: ULong, max: UInt) = stored { inner.readAt(offset, max) }

    override fun writeAt(offset: ULong, data: ByteArray) = stored { inner.writeAt(offset, data) }

    override fun finish(name: String) = stored { inner.finish(name) }

    override fun release() = stored { inner.release() }
}

// A refusal says why; anything else means that the folder cannot be opened.
internal class GuardedFolders(private val inner: FolderSharing) : FolderSharing {
    override fun resolve(folder: String): SharedRoot = try {
        inner.resolve(folder)
    } catch (e: ShareException) {
        throw e
    } catch (@Suppress("TooGenericExceptionCaught") _: Throwable) {
        throw ShareException.Missing()
    }

    override fun list(location: String, path: List<String>): FolderReader =
        stored { GuardedReader(inner.list(location, path)) }

    override fun `open`(location: String, path: List<String>): OpenFile =
        stored { GuardedOpenFile(inner.`open`(location, path)) }
}

private class GuardedReader(private val inner: FolderReader) : FolderReader {
    override fun nextBlock() = stored { inner.nextBlock() }

    override fun release() = stored { inner.release() }
}

internal class GuardedSource(private val inner: FileSource) : FileSource {
    override fun open(): OpenFile = stored { GuardedOpenFile(inner.open()) }
}

private class GuardedOpenFile(private val inner: OpenFile) : OpenFile {
    override fun info() = stored { inner.info() }

    override fun readAt(offset: ULong, max: UInt) = stored { inner.readAt(offset, max) }

    override fun release() = stored { inner.release() }
}

internal class GuardedSecrets(private val inner: SecretStore) : SecretStore {
    override fun load(key: String) = guarded { inner.load(key) }

    override fun store(key: String, value: ByteArray) = guarded { inner.store(key, value) }

    override fun delete(key: String) = guarded { inner.delete(key) }
}

internal class GuardedHooks(private val inner: PlatformHooks) : PlatformHooks {
    override fun wantsBindSocket() = guarded { inner.wantsBindSocket() }

    override fun bindSocket(fd: Int) = guarded { inner.bindSocket(fd) }

    override fun setDiscoveryAdvertisement(instance: AdvertisedInstance?) =
        guarded { inner.setDiscoveryAdvertisement(instance) }

    override fun setDiscoveryBrowsing(on: Boolean) = guarded { inner.setDiscoveryBrowsing(on) }

    override fun setPairingAdvertisement(advertisement: PairingAdvertisement?) =
        guarded { inner.setPairingAdvertisement(advertisement) }

    override fun setPairingBrowsing(on: Boolean) = guarded { inner.setPairingBrowsing(on) }

    override fun localInterfaces() = guarded { inner.localInterfaces() }
}

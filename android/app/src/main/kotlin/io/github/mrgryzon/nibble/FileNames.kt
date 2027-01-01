// SPDX-License-Identifier: GPL-3.0-or-later
package io.github.mrgryzon.nibble

/*
 * File and folder names, without Android, so that the JVM tests cover them. A name from another
 * device is untrusted, and every file name is private: it is never logged or saved.
 */

/** Where files are stored without a choice: shared storage, through MediaStore. */
internal const val DEFAULT_FOLDER = "Download/Nibble Link"

/** The one provider whose folders are accepted: it numbers a taken name, and nothing else is known to. */
internal const val STORAGE_PROVIDER = "com.android.externalstorage.documents"

/** Longer names make the providers fail when they have to number them. */
internal val NAME_LIMITS = listOf(240, 143, 64)

private val PARTIAL = Regex("""\.nibble-[0-9a-f]{32}-[0-9]{1,3}\.part""")

/** The core's name of an unfinished file; nothing else is created or deleted. */
internal fun isPartialName(name: String) = PARTIAL.matches(name)

/**
 * The provider numbers a taken name itself, but behind the whole name if it does not know the
 * extension (`a.foo (1)`). False then.
 */
internal fun keepsExtension(got: String, wanted: String): Boolean {
    val dot = wanted.lastIndexOf('.')
    return dot <= 0 || got.endsWith(wanted.substring(dot), ignoreCase = true)
}

private const val ELLIPSIS = "\u2026"
private const val TAIL = 12

/** [name] in at most [max] characters, cut in the middle so that the extension stays visible. */
internal fun shortName(name: String, max: Int): String {
    val points = name.codePointCount(0, name.length)
    if (points <= max) return name
    val dot = name.lastIndexOf('.')
    val extension = if (dot > 0) name.codePointCount(dot, name.length) else 0
    // The extension and a few characters before it.
    val tail = (extension + 4).coerceIn(minOf(TAIL, max / 2), max - 2)
    val head = max - 1 - tail
    return name.substring(0, name.offsetByCodePoints(0, head)) + ELLIPSIS +
        name.substring(name.offsetByCodePoints(name.length, -tail))
}

/** The folder of a tree document ID such as `primary:Documents/x`, to show it. */
internal fun folderPath(documentId: String, card: String): String {
    val volume = documentId.substringBefore(':')
    val path = documentId.substringAfter(':', "")
    return when {
        volume == "primary" -> path
        path.isEmpty() -> card
        else -> "$card: $path"
    }
}

/** The document ID of the child [name] of the folder [parent]. */
internal fun childId(parent: String, name: String) =
    if (parent.endsWith(':')) parent + name else "$parent/$name"

/** Why a picked tree cannot be shared. The system's picker refuses more than this. */
internal enum class Unsharable { ROOT, HIDDEN }

/** [documentId] as the storage provider gives it: `primary:Documents/x`. */
internal fun unsharable(documentId: String): Unsharable? {
    val volume = documentId.substringBefore(':')
    val parts = documentId.substringAfter(':', "").split('/').filter { it.isNotEmpty() }
    return when {
        // "home" is a second name of Documents; any other volume without a path is a whole disk.
        parts.isEmpty() && volume != "home" -> Unsharable.ROOT
        parts.any { it.startsWith('.') } -> Unsharable.HIDDEN
        else -> null
    }
}

/** A name that may be listed to another device and asked for: not hidden, and only one name. */
internal fun isSharedName(name: String) =
    name.isNotEmpty() && !name.startsWith('.') && '/' !in name && '\\' !in name

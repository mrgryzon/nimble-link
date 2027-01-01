// SPDX-License-Identifier: GPL-3.0-or-later
package io.github.mrgryzon.nibble

/*
 * What we can open without help of the app that shares it: received files and the folders the user
 * gave us. Any app can name those to have us send them, so the user is asked first. The parts
 * without Android, so that the JVM can test them.
 */

private fun plainId(id: String): String {
    // "home" is a second name of Documents.
    if (!id.substringBefore(':').equals("home", ignoreCase = true)) return id
    val path = id.substringAfter(':', "")
    return if (path.isEmpty()) "primary:Documents" else "primary:Documents/$path"
}

/**
 * Is the document [id] of the storage provider [tree] itself or below it? Case is ignored, as the
 * file system does, and a way that cannot be told counts as below.
 */
internal fun underTree(tree: String, id: String): Boolean {
    val folder = plainId(tree).trimEnd('/')
    val document = plainId(id)
    if (document.split('/', ':').any { it == "." || it == ".." }) return true
    val below = if (folder.endsWith(':')) folder else "$folder/"
    return document.equals(folder, ignoreCase = true) || document.startsWith(below, ignoreCase = true)
}

/**
 * Of a MediaStore query for one URI: [owners] is the owner of each row, null if the query failed
 * or has no such column. Only a single row of another owner (or of none) is surely not ours.
 */
internal fun mayBeOurItem(owners: List<String?>?, ownPackage: String) =
    owners == null || owners.size != 1 || owners[0] == ownPackage

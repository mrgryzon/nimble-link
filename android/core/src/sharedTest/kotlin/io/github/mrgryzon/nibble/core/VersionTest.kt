// SPDX-License-Identifier: GPL-3.0-or-later
package io.github.mrgryzon.nibble.core

import io.github.mrgryzon.nibble.core.ffi.version
import org.junit.Assert.assertTrue
import org.junit.Test

/** Calls Rust through the committed bindings, JNA and the native library. */
class VersionTest {
    @Test
    fun versionComesFromRust() {
        val version = version()
        assertTrue(version, Regex("""\d+\.\d+\.\d+.*""").matches(version))
    }
}

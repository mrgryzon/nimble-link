// SPDX-License-Identifier: GPL-3.0-or-later
package io.github.mrgryzon.nibble

import android.annotation.SuppressLint
import android.content.Context
import android.content.SharedPreferences

private const val KEY = "sync"

internal fun preferences(context: Context): SharedPreferences =
    context.getSharedPreferences("settings", Context.MODE_PRIVATE)

/** The user's "Sync" switch, on by default. */
internal fun syncWanted(context: Context) = preferences(context).getBoolean(KEY, true)

@SuppressLint("UseKtx") // androidx.core only for this is not worth it.
internal fun saveSyncWanted(context: Context, on: Boolean) =
    preferences(context).edit().putBoolean(KEY, on).apply()

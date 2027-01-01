// SPDX-License-Identifier: GPL-3.0-or-later
package io.github.mrgryzon.nibble

import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.PaddingValues
import androidx.compose.foundation.lazy.LazyColumn
import androidx.compose.foundation.lazy.items
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.Text
import androidx.compose.runtime.Composable
import androidx.compose.runtime.remember
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.res.stringResource
import androidx.compose.ui.unit.dp

/** The copyrights and licences of what is inside the app. The build writes the file. */
@Composable
internal fun LicencesScreen() {
    val context = LocalContext.current
    // By paragraph: one text of this length would take seconds to lay out.
    val paragraphs = remember {
        context.assets.open("third-party.txt").bufferedReader().use { it.readText() }.split("\n\n")
    }
    Frame(stringResource(R.string.licences)) { modifier ->
        LazyColumn(
            modifier,
            contentPadding = PaddingValues(start = 16.dp, end = 16.dp, bottom = 24.dp),
            verticalArrangement = Arrangement.spacedBy(12.dp),
        ) {
            items(paragraphs) { Text(it, style = MaterialTheme.typography.bodySmall) }
        }
    }
}

// SPDX-License-Identifier: GPL-3.0-or-later
package io.github.mrgryzon.nibble

import android.content.ActivityNotFoundException
import android.content.Context
import android.content.Intent
import android.widget.Toast
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.padding
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.Text
import androidx.compose.runtime.Composable
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.res.stringResource
import androidx.compose.ui.unit.dp
import androidx.core.net.toUri

private const val SOURCE = "https://github.com/mrgryzon/nimble-link"

/** Where to donate. The window on the PC has the same links. */
internal const val SPONSORS = "https://github.com/sponsors/mrgryzon"
internal const val KOFI = "https://ko-fi.com/mrgryzon"

/** What this is, and where to donate. The app itself connects to none of these sites. */
@Composable
internal fun AboutScreen(onLicences: () -> Unit) {
    val context = LocalContext.current
    val version = context.packageManager.getPackageInfo(context.packageName, 0).versionName.orEmpty()
    Page(R.string.about) {
        Box(Modifier.fillMaxWidth(), contentAlignment = Alignment.Center) {
            StatePicture(Picture.LINKED, 96.dp)
        }
        Line(R.string.about_what)
        Group {
            Fact(R.string.fact_version, version)
            Text(
                stringResource(R.string.about_license),
                Modifier.padding(horizontal = 14.dp, vertical = 10.dp),
                style = MaterialTheme.typography.bodyMedium,
            )
        }
        Group {
            Link(R.string.about_source) { open(context, SOURCE) }
            Divide()
            NavRow(R.drawable.ic_info, stringResource(R.string.licences), onClick = onLicences)
        }
        Heading(R.string.about_donate)
        Line(R.string.about_donate_what)
        Group {
            Link(R.string.about_sponsors) { open(context, SPONSORS) }
            Divide()
            Link(R.string.about_kofi) { open(context, KOFI) }
        }
    }
}

@Composable
private fun Link(title: Int, onClick: () -> Unit) =
    NavRow(R.drawable.ic_link, stringResource(title), onClick = onClick)

private fun open(context: Context, url: String) {
    try {
        context.startActivity(Intent(Intent.ACTION_VIEW, url.toUri()))
    } catch (_: ActivityNotFoundException) {
        Toast.makeText(context, R.string.no_browser, Toast.LENGTH_LONG).show()
    }
}

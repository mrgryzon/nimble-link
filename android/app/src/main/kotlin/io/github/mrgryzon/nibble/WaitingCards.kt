// SPDX-License-Identifier: GPL-3.0-or-later
package io.github.mrgryzon.nibble

import android.content.ActivityNotFoundException
import android.content.ComponentName
import android.content.Context
import android.content.Intent
import android.graphics.Bitmap
import android.graphics.ImageDecoder
import android.net.Uri
import android.text.format.DateFormat
import android.text.format.Formatter
import android.widget.Toast
import androidx.compose.foundation.Image
import androidx.compose.foundation.layout.FlowRow
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.heightIn
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.text.selection.SelectionContainer
import androidx.compose.material3.Button
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.Text
import androidx.compose.runtime.Composable
import androidx.compose.runtime.collectAsState
import androidx.compose.runtime.getValue
import androidx.compose.runtime.key
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.produceState
import androidx.compose.runtime.remember
import androidx.compose.runtime.setValue
import androidx.compose.ui.Modifier
import androidx.compose.ui.graphics.asImageBitmap
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.platform.LocalResources
import androidx.compose.ui.res.stringResource
import androidx.compose.ui.text.style.TextOverflow
import androidx.compose.ui.unit.dp
import io.github.mrgryzon.nibble.core.ffi.DeviceKind
import io.github.mrgryzon.nibble.core.ffi.WaitingClip
import java.io.IOException
import java.nio.ByteBuffer
import java.util.Date
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.withContext

private const val LINES = 4

/** The longer side of the picture on a card, in pixels. */
private const val THUMBNAIL = 720

/** What waits to be taken, a card each. **The text is private**: nothing of it is saved. */
@Composable
internal fun WaitingCards() {
    val waiting by NodeRunner.waiting.collectAsState()
    waiting.forEach { clip -> key(clip.id) { WaitingCard(clip) } }
}

@Composable
private fun WaitingCard(clip: WaitingClip) {
    val context = LocalContext.current
    val resources = LocalResources.current
    val peers by NodeRunner.peers.collectAsState()
    val peer = peers.find { it.id == clip.from }
    val name = resources.shownName(peer?.name.orEmpty(), peer?.kind ?: DeviceKind.UNSPECIFIED)
    val time = DateFormat.getTimeFormat(context).format(Date(clip.arrivedUnix.toLong() * 1000))
    // Not the size of a password: that says how long it is.
    val sub = if (clip.sensitive) {
        time
    } else {
        "$time · ${Formatter.formatShortFileSize(context, clip.size.toLong())}"
    }
    val text = clip.text?.takeUnless { clip.sensitive }
    val link = remember(clip.id) { text?.let(::webLink) }
    Group {
        Item(leading = { Tile(if (clip.sensitive) R.drawable.ic_lock else R.drawable.ic_clipboard, Tone.AMBER) }) {
            Title(resources.clipTitle(clip, name))
            Sub(sub)
        }
        if (text != null) CardText(clip, text)
        // Not by itself: the system decodes what another device made.
        var show by remember { mutableStateOf(false) }
        val picture = clip.image != null && !clip.sensitive
        if (picture && show) Thumbnail(clip)
        FlowRow(
            Modifier.fillMaxWidth().padding(horizontal = 14.dp, vertical = 8.dp),
            horizontalArrangement = Arrangement.spacedBy(8.dp),
        ) {
            Button({ if (!NodeRunner.takeClip(clip.id)) clipGone(context, clip.id) }) {
                Text(stringResource(R.string.action_copy))
            }
            if (picture && !show) {
                TextAction(stringResource(R.string.action_show_picture), { show = true })
            }
            if (text != null) {
                TextAction(stringResource(R.string.action_share), { share(context, text) })
            }
            if (link != null) {
                TextAction(stringResource(R.string.action_open_link), { openLink(context, link) })
            }
            TextAction(
                stringResource(R.string.action_discard),
                { if (!NodeRunner.discardClip(clip.id)) clipGone(context, clip.id) },
            )
        }
    }
}

@Composable
private fun CardText(clip: WaitingClip, text: String) {
    val drawn = remember(clip.id) { cardText(text) }
    var open by remember { mutableStateOf(false) }
    var longer by remember { mutableStateOf(false) }
    SelectionContainer {
        Text(
            drawn,
            Modifier.fillMaxWidth().padding(horizontal = 14.dp),
            maxLines = if (open) Int.MAX_VALUE else LINES,
            overflow = TextOverflow.Ellipsis,
            style = MaterialTheme.typography.bodyLarge,
            onTextLayout = { if (!open) longer = it.hasVisualOverflow },
        )
    }
    if (longer) {
        TextAction(
            stringResource(if (open) R.string.action_show_less else R.string.action_show_more),
            { open = !open },
            Modifier.padding(horizontal = 6.dp),
        )
    }
}

@Composable
private fun Thumbnail(clip: WaitingClip) {
    val context = LocalContext.current
    val picture by produceState<Bitmap?>(null, clip.id) {
        val data = NodeRunner.waitingImage(clip.id) ?: return@produceState
        value = withContext(Dispatchers.Default) { thumbnail(data) }
        if (value == null) Toast.makeText(context, R.string.picture_unreadable, Toast.LENGTH_SHORT).show()
    }
    picture?.let {
        Image(it.asImageBitmap(), null, Modifier.fillMaxWidth().heightIn(max = 240.dp).padding(horizontal = 14.dp))
    }
}

/** A small copy; null for what cannot be decoded or is too large to. */
private fun thumbnail(data: ByteArray): Bitmap? = try {
    ImageDecoder.decodeBitmap(ImageDecoder.createSource(ByteBuffer.wrap(data))) { decoder, info, _ ->
        val width = info.size.width
        val height = info.size.height
        if (width.toLong() * height > MAX_PIXELS) throw IOException("too large")
        val longer = maxOf(width, height)
        if (longer > THUMBNAIL) {
            decoder.setTargetSize(
                maxOf(1, width * THUMBNAIL / longer),
                maxOf(1, height * THUMBNAIL / longer),
            )
        }
        decoder.allocator = ImageDecoder.ALLOCATOR_SOFTWARE
    }
} catch (_: IOException) {
    null
} catch (_: RuntimeException) {
    null
}

/**
 * Hands the text to the app the user picks: the one place where it goes into an Intent. Not to
 * our own share target, which would send it on to the other devices.
 */
private fun share(context: Context, text: String) {
    val send = Intent(Intent.ACTION_SEND).setType("text/plain").putExtra(Intent.EXTRA_TEXT, text)
    val chooser = Intent.createChooser(send, null).putExtra(
        Intent.EXTRA_EXCLUDE_COMPONENTS,
        arrayOf(ComponentName(context, SendTextActivity::class.java)),
    )
    try {
        context.startActivity(chooser)
    } catch (_: RuntimeException) {
        // Too large for Binder. The message could hold the text.
        Toast.makeText(context, R.string.send_too_large, Toast.LENGTH_SHORT).show()
    }
}

private fun openLink(context: Context, link: String) {
    try {
        context.startActivity(Intent(Intent.ACTION_VIEW, Uri.parse(link).normalizeScheme()))
    } catch (_: ActivityNotFoundException) {
        Toast.makeText(context, R.string.no_browser, Toast.LENGTH_SHORT).show()
    }
}

// SPDX-License-Identifier: GPL-3.0-or-later
package io.github.mrgryzon.nibble

import androidx.compose.foundation.Canvas
import androidx.compose.foundation.Image
import androidx.compose.foundation.layout.size
import androidx.compose.material3.MaterialTheme
import androidx.compose.runtime.Composable
import androidx.compose.ui.Modifier
import androidx.compose.ui.geometry.CornerRadius
import androidx.compose.ui.geometry.Offset
import androidx.compose.ui.geometry.Size
import androidx.compose.ui.graphics.PathEffect
import androidx.compose.ui.graphics.StrokeCap
import androidx.compose.ui.graphics.drawscope.Stroke
import androidx.compose.ui.res.painterResource
import androidx.compose.ui.unit.Dp
import androidx.compose.ui.unit.dp

/** What the four tiles of the icon show, as in the window on the PC. */
internal enum class Picture {
    /** At least one device is connected. */
    LINKED,
    /** Nothing is connected now. */
    WAITING,
    /** "Sync" is off. */
    OFF,
    /** Sync failed, or local network access is missing. */
    ATTENTION,
}

internal fun picture(state: SyncState): Picture = when (state) {
    SyncState.Stopped -> Picture.OFF
    is SyncState.Failed -> Picture.ATTENTION
    SyncState.Starting, SyncState.NoWifi -> Picture.WAITING
    is SyncState.Silent -> if (state.blocked) Picture.ATTENTION else Picture.WAITING
    is SyncState.Running -> when {
        state.blocked -> Picture.ATTENTION
        state.connected > 0 -> Picture.LINKED
        else -> Picture.WAITING
    }
}

/** Decoration: the words beside it say the same. */
@Composable
internal fun StatePicture(picture: Picture, size: Dp = 56.dp) = Image(
    painterResource(
        when (picture) {
            Picture.LINKED -> R.drawable.state_linked
            Picture.WAITING -> R.drawable.state_waiting
            Picture.OFF -> R.drawable.state_off
            Picture.ATTENTION -> R.drawable.state_attention
        },
    ),
    null,
    Modifier.size(size),
)

/** Four empty places: no device yet. */
@Composable
internal fun EmptyPicture(size: Dp = 96.dp) {
    val color = MaterialTheme.colorScheme.outline
    Canvas(Modifier.size(size)) {
        // The coordinates of the 128x128 drawing.
        val unit = this.size.width / 128f
        val stroke = Stroke(
            width = 4 * unit,
            cap = StrokeCap.Round,
            pathEffect = PathEffect.dashPathEffect(floatArrayOf(7.5f * unit, 6.5f * unit)),
        )
        for (x in listOf(16f, 69f)) {
            for (y in listOf(12f, 65f)) {
                drawRoundRect(
                    color,
                    topLeft = Offset(x * unit, y * unit),
                    size = Size(43 * unit, 43 * unit),
                    cornerRadius = CornerRadius(12 * unit),
                    style = stroke,
                )
            }
        }
    }
}

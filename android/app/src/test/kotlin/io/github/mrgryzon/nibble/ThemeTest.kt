// SPDX-License-Identifier: GPL-3.0-or-later
package io.github.mrgryzon.nibble

import androidx.compose.material3.ColorScheme
import androidx.compose.ui.graphics.Color
import androidx.compose.ui.graphics.luminance
import org.junit.Assert.assertEquals
import org.junit.Test

private fun contrast(a: Color, b: Color): Float {
    val (low, high) = listOf(a.luminance(), b.luminance()).sorted()
    return (high + 0.05f) / (low + 0.05f)
}

/** The colour pairs that the pages draw with, in both schemes. */
class ThemeTest {
    private fun text(c: ColorScheme, e: Extra) = mapOf(
        "text on the page" to (c.onBackground to c.background),
        "text on a card" to (c.onSurface to c.surfaceContainerLowest),
        "text in a menu" to (c.onSurface to c.surfaceContainer),
        "text in a dialog" to (c.onSurface to c.surfaceContainerHigh),
        "grey text on the page" to (c.onSurfaceVariant to c.background),
        "grey text on a card" to (c.onSurfaceVariant to c.surfaceContainerLowest),
        "grey text on the grey card" to (c.onSurfaceVariant to c.surfaceVariant),
        "grey text on the tinted card" to (c.onSurfaceVariant to c.primaryContainer),
        "grey text in a dialog" to (c.onSurfaceVariant to c.surfaceContainerHigh),
        "filled button" to (c.onPrimary to c.primary),
        "tinted card" to (c.onPrimaryContainer to c.primaryContainer),
        "tonal button" to (c.onSecondaryContainer to c.secondaryContainer),
        "error button" to (c.onError to c.error),
        "error box" to (c.onErrorContainer to c.errorContainer),
        "snackbar" to (c.inverseOnSurface to c.inverseSurface),
        "error text on a card" to (c.error to c.surfaceContainerLowest),
        "error text on the page" to (c.error to c.background),
        "text button on the page" to (e.accentText to c.background),
        "text button on a card" to (e.accentText to c.surfaceContainerLowest),
        "text button in a dialog" to (e.accentText to c.surfaceContainerHigh),
        "text button on the tinted card" to (e.accentText to c.primaryContainer),
        "text button on the grey card" to (e.accentText to c.surfaceVariant),
        "connected on the page" to (e.success to c.background),
        "connected on a card" to (e.success to c.surfaceContainerLowest),
        "amber tile" to (c.onTertiaryContainer to c.tertiaryContainer),
    )

    private fun controls(c: ColorScheme, e: Extra) = mapOf(
        "button on the page" to (c.primary to c.background),
        "switch on, on a card" to (c.primary to c.surfaceContainerLowest),
        "switch on, on the tinted card" to (c.primary to c.primaryContainer),
        "thumb of a switch that is on" to (c.onPrimary to c.primary),
        "outline on a card" to (c.outline to c.surfaceContainerLowest),
        "thumb of a switch that is off" to (c.outline to c.surfaceContainerHighest),
        "icon in a tinted tile" to (e.accentText to c.primaryContainer),
        "icon in a grey tile" to (c.onSurfaceVariant to c.surfaceVariant),
        "warning on a card" to (c.tertiary to c.surfaceContainerLowest),
    )

    private fun tooLow(atLeast: Float, pairs: Map<String, Pair<Color, Color>>) =
        pairs.mapValues { contrast(it.value.first, it.value.second) }.filterValues { it < atLeast }

    @Test
    fun textCanBeRead() {
        assertEquals(emptyMap<String, Float>(), tooLow(4.5f, text(LightColors, LightExtra)))
        assertEquals(emptyMap<String, Float>(), tooLow(4.5f, text(DarkColors, DarkExtra)))
    }

    @Test
    fun controlsStandOut() {
        assertEquals(emptyMap<String, Float>(), tooLow(3f, controls(LightColors, LightExtra)))
        assertEquals(emptyMap<String, Float>(), tooLow(3f, controls(DarkColors, DarkExtra)))
    }
}

// SPDX-License-Identifier: GPL-3.0-or-later
package io.github.mrgryzon.nibble

import androidx.compose.foundation.isSystemInDarkTheme
import androidx.compose.material3.ColorScheme
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.darkColorScheme
import androidx.compose.material3.lightColorScheme
import androidx.compose.runtime.Composable
import androidx.compose.runtime.CompositionLocalProvider
import androidx.compose.runtime.staticCompositionLocalOf
import androidx.compose.ui.graphics.Color

/**
 * One look for the phone and the window on the PC: indigo, amber for arriving files, neutral
 * surfaces. Not the wallpaper's colours. Every role that the components used here draw with is
 * set, so that none of Material's purple is left. ThemeTest holds the contrast of the pairs.
 */
internal val LightColors: ColorScheme = lightColorScheme(
    primary = Color(0xFF5B55C9),
    onPrimary = Color.White,
    primaryContainer = Color(0xFFE9E7F9),
    onPrimaryContainer = Color(0xFF26232B),
    inversePrimary = Color(0xFFBDB9FF),
    secondary = Color(0xFF5E5A6A),
    onSecondary = Color.White,
    secondaryContainer = Color(0xFFEBEAEE),
    onSecondaryContainer = Color(0xFF26232B),
    tertiary = Color(0xFF8A5A00),
    onTertiary = Color.White,
    tertiaryContainer = Color(0xFFFDF0D5),
    onTertiaryContainer = Color(0xFF8A5A00),
    background = Color(0xFFFAFAFB),
    onBackground = Color(0xFF26232B),
    surface = Color(0xFFFAFAFB),
    onSurface = Color(0xFF26232B),
    surfaceVariant = Color(0xFFEBEAEE),
    onSurfaceVariant = Color(0xFF5B5763),
    surfaceTint = Color(0xFF5B55C9),
    inverseSurface = Color(0xFF323237),
    inverseOnSurface = Color(0xFFF4F3F6),
    error = Color(0xFFB3261E),
    onError = Color.White,
    errorContainer = Color(0xFFF9DEDC),
    onErrorContainer = Color(0xFF410E0B),
    outline = Color(0xFF76727E),
    outlineVariant = Color(0xFFE1E0E5),
    scrim = Color.Black,
    surfaceBright = Color.White,
    surfaceDim = Color(0xFFDDDCE1),
    surfaceContainerLowest = Color.White,
    surfaceContainerLow = Color.White,
    surfaceContainer = Color.White,
    surfaceContainerHigh = Color(0xFFF4F3F6),
    surfaceContainerHighest = Color(0xFFE9E8EC),
)

internal val DarkColors: ColorScheme = darkColorScheme(
    primary = Color(0xFF6C66DD),
    onPrimary = Color.White,
    primaryContainer = Color(0xFF2A2846),
    onPrimaryContainer = Color.White,
    inversePrimary = Color(0xFF5B55C9),
    secondary = Color(0xFFC7C4D0),
    onSecondary = Color(0xFF2F2C38),
    secondaryContainer = Color(0xFF46464C),
    onSecondaryContainer = Color.White,
    tertiary = Color(0xFFFFB545),
    onTertiary = Color(0xFF3D2800),
    tertiaryContainer = Color(0xFF4A3D22),
    onTertiaryContainer = Color(0xFFFFC56B),
    background = Color(0xFF222226),
    onBackground = Color.White,
    surface = Color(0xFF222226),
    onSurface = Color.White,
    surfaceVariant = Color(0xFF3A3A40),
    onSurfaceVariant = Color(0xFFC3C0C9),
    surfaceTint = Color(0xFF6C66DD),
    inverseSurface = Color(0xFFE6E4EA),
    inverseOnSurface = Color(0xFF2A2A2E),
    error = Color(0xFFFFB4AB),
    onError = Color(0xFF690005),
    errorContainer = Color(0xFF93000A),
    onErrorContainer = Color(0xFFFFDAD6),
    outline = Color(0xFF96929E),
    outlineVariant = Color(0xFF424248),
    scrim = Color.Black,
    surfaceBright = Color(0xFF424248),
    surfaceDim = Color(0xFF222226),
    surfaceContainerLowest = Color(0xFF2C2C31),
    surfaceContainerLow = Color(0xFF2C2C31),
    surfaceContainer = Color(0xFF323237),
    surfaceContainerHigh = Color(0xFF323237),
    surfaceContainerHighest = Color(0xFF424248),
)

/** What Material has no role for. */
internal data class Extra(
    /** The accent as text and icons: in the dark the accent itself is too dim for that. */
    val accentText: Color,
    /** "Connected". */
    val success: Color,
)

internal val LightExtra = Extra(accentText = Color(0xFF5B55C9), success = Color(0xFF18794A))
internal val DarkExtra = Extra(accentText = Color(0xFFBDB9FF), success = Color(0xFF6FD6A0))

internal val LocalExtra = staticCompositionLocalOf { LightExtra }

@Composable
internal fun NibbleTheme(content: @Composable () -> Unit) {
    val dark = isSystemInDarkTheme()
    CompositionLocalProvider(LocalExtra provides if (dark) DarkExtra else LightExtra) {
        MaterialTheme(colorScheme = if (dark) DarkColors else LightColors, content = content)
    }
}

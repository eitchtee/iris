package com.iris.android.ui

import androidx.compose.material3.LocalContentColor
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.darkColorScheme
import androidx.compose.runtime.Composable
import androidx.compose.runtime.CompositionLocalProvider
import androidx.compose.ui.graphics.Brush
import androidx.compose.ui.graphics.Color
import com.iris.android.data.HostOs

object Palette {
    val Background = Color(0xFF0B0D12)
    val Surface = Color(0xFF12151E)
    val Card = Color(0xFF181C27)
    val Border = Color(0xFF242A3A)
    val BorderStrong = Color(0xFF3A4258)
    val Text = Color(0xFFF3F5FA)
    val Muted = Color(0xFF9AA4BA)
    val Accent = Color(0xFF7C5CFC)
    val Online = Color(0xFF22C55E)
    val Warning = Color(0xFFF59E0B)
    val Danger = Color(0xFFFCA5A5)
    val Recording = Color(0xFFDC2626)

    /** For what floats over the remote screen. */
    val Glass = Color(0xE610131B)
}

/** The screen on the card of a device that is online, from its top left to its bottom right. */
fun glow(os: HostOs?): Brush = Brush.linearGradient(
    when (os) {
        HostOs.MACOS -> listOf(Color(0xFF35598F), Color(0xFF16233A))
        HostOs.WINDOWS -> listOf(Color(0xFF25705C), Color(0xFF122B25))
        null -> listOf(Color(0xFF5243A8), Color(0xFF1E1A3A))
    },
)

private val Colors = darkColorScheme(
    primary = Palette.Accent,
    onPrimary = Color.White,
    primaryContainer = Color(0xFF2A2450),
    onPrimaryContainer = Color(0xFFD6CCFF),
    secondaryContainer = Color(0xFF2A2450),
    onSecondaryContainer = Color(0xFFD6CCFF),
    background = Palette.Background,
    onBackground = Palette.Text,
    surface = Palette.Background,
    onSurface = Palette.Text,
    surfaceVariant = Palette.Card,
    onSurfaceVariant = Palette.Muted,
    surfaceContainerLowest = Palette.Background,
    surfaceContainerLow = Palette.Surface,
    surfaceContainer = Palette.Surface,
    surfaceContainerHigh = Palette.Card,
    surfaceContainerHighest = Palette.Card,
    outline = Palette.Border,
    outlineVariant = Palette.Border,
    error = Palette.Danger,
)

@Composable
fun IrisTheme(content: @Composable () -> Unit) = MaterialTheme(colorScheme = Colors) {
    // Text is black outside of a Surface, which the remote screen has none of.
    CompositionLocalProvider(LocalContentColor provides Palette.Text, content = content)
}

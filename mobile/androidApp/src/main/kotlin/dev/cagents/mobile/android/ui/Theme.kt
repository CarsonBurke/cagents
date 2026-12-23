package dev.cagents.mobile.android.ui

import androidx.compose.foundation.isSystemInDarkTheme
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.darkColorScheme
import androidx.compose.material3.lightColorScheme
import androidx.compose.runtime.Composable
import androidx.compose.runtime.Immutable
import androidx.compose.runtime.staticCompositionLocalOf
import androidx.compose.ui.graphics.Color

// The desktop app's accent (DEFAULT_ACCENT_ON_DARK and _ON_LIGHT in
// src/settings.rs), with Material roles toned from its hue, on the desktop's
// neutral greys rather than Material's tinted surfaces, so the phone and the
// computer show one cagents. Dynamic colour would trade it for the
// wallpaper's.
private val LightScheme = lightColorScheme(
    primary = Color(0xFF3B4A99),
    onPrimary = Color.White,
    primaryContainer = Color(0xFFDDE1FF),
    onPrimaryContainer = Color(0xFF0B1A5C),
    secondary = Color(0xFF3B4A99),
    onSecondary = Color.White,
    secondaryContainer = Color(0xFFDDE1FF),
    onSecondaryContainer = Color(0xFF0B1A5C),
    background = Color(0xFFFAFAFA),
    onBackground = Color(0xFF1B1B1B),
    surface = Color(0xFFFAFAFA),
    onSurface = Color(0xFF1B1B1B),
    surfaceVariant = Color(0xFFE2E2E2),
    onSurfaceVariant = Color(0xFF474747),
    surfaceContainerLowest = Color(0xFFFFFFFF),
    surfaceContainerLow = Color(0xFFF4F4F4),
    surfaceContainer = Color(0xFFEEEEEE),
    surfaceContainerHigh = Color(0xFFE8E8E8),
    surfaceContainerHighest = Color(0xFFE2E2E2),
    outline = Color(0xFF777777),
    outlineVariant = Color(0xFFC6C6C6),
)

private val DarkScheme = darkColorScheme(
    primary = Color(0xFFA7BAFF),
    onPrimary = Color(0xFF14256B),
    primaryContainer = Color(0xFF2E3C80),
    onPrimaryContainer = Color(0xFFDDE1FF),
    secondary = Color(0xFFA7BAFF),
    onSecondary = Color(0xFF14256B),
    secondaryContainer = Color(0xFF2E3C80),
    onSecondaryContainer = Color(0xFFDDE1FF),
    background = Color(0xFF1B1B1B),
    onBackground = Color(0xFFE2E2E2),
    surface = Color(0xFF1B1B1B),
    onSurface = Color(0xFFE2E2E2),
    surfaceVariant = Color(0xFF3D3D3D),
    onSurfaceVariant = Color(0xFFC4C4C4),
    surfaceContainerLowest = Color(0xFF131313),
    surfaceContainerLow = Color(0xFF1F1F1F),
    surfaceContainer = Color(0xFF232323),
    surfaceContainerHigh = Color(0xFF2B2B2B),
    surfaceContainerHighest = Color(0xFF333333),
    outline = Color(0xFF8E8E8E),
    outlineVariant = Color(0xFF444444),
)

/**
 * Colours for states Material's scheme has no role for. Attention is the
 * desktop's yellow (ATTENTION_ON_DARK and _ON_LIGHT in src/settings.rs), kept
 * for what needs the person, as work in progress takes the accent.
 */
@Immutable
data class StatusColors(val attention: Color, val onAttention: Color, val working: Color, val success: Color, val merged: Color)

val LocalStatusColors = staticCompositionLocalOf {
    StatusColors(Color(0xFF8E5F00), Color.White, Color(0xFF3B4A99), Color(0xFF2E7D32), Color(0xFF7A3FD0))
}

@Composable
fun CagentsTheme(content: @Composable () -> Unit) {
    val dark = isSystemInDarkTheme()
    val scheme = if (dark) DarkScheme else LightScheme
    val status = if (dark) {
        StatusColors(Color(0xFFF7E062), Color(0xFF1B1B1B), scheme.primary, Color(0xFF8CD48F), Color(0xFFC3A1FF))
    } else {
        StatusColors(Color(0xFF8E5F00), Color.White, scheme.primary, Color(0xFF2E7D32), Color(0xFF7A3FD0))
    }
    androidx.compose.runtime.CompositionLocalProvider(LocalStatusColors provides status) {
        MaterialTheme(colorScheme = scheme, content = content)
    }
}

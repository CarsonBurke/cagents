package dev.cagents.mobile.android.ui

import androidx.compose.foundation.layout.WindowInsets
import androidx.compose.foundation.layout.ime
import androidx.compose.material3.ExperimentalMaterial3Api
import androidx.compose.material3.SheetState
import androidx.compose.runtime.Composable
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.mutableIntStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.snapshotFlow
import androidx.compose.ui.Modifier
import androidx.compose.ui.layout.onSizeChanged
import androidx.compose.ui.platform.LocalDensity
import androidx.compose.ui.platform.LocalWindowInfo
import kotlin.time.Duration.Companion.milliseconds
import kotlinx.coroutines.delay
import kotlinx.coroutines.flow.collectLatest
import kotlinx.coroutines.flow.first

/**
 * Keeps all of a sheet in the window as what is in it grows, such as once the
 * computer says what can be chosen. Material moves a sheet to its new height
 * by itself, except when it changes just as the sheet finishes moving: it then
 * stays where it was, with its end below the window or the keyboard, until
 * something else changes its height. Put it first on the sheet's content.
 */
@OptIn(ExperimentalMaterial3Api::class)
@Composable
internal fun Modifier.keepSheetInView(sheet: SheetState): Modifier {
    val height = remember { mutableIntStateOf(0) }
    val window = LocalWindowInfo.current
    val keyboard = WindowInsets.ime
    val density = LocalDensity.current
    LaunchedEffect(sheet, window, keyboard, density) {
        // Read here rather than while composing, so growing doesn't compose the whole sheet again for each frame.
        snapshotFlow { Triple(height.intValue, keyboard.getBottom(density), window.containerSize.height) }.collectLatest { (height) ->
            // Not laid out yet, so it isn't anywhere.
            if (height == 0) return@collectLatest
            // Once it has settled, so this doesn't trail the keyboard.
            delay(SETTLED)
            snapshotFlow { sheet.isAnimationRunning }.first { !it }
            // By where it is, as one left behind may count as hidden while it shows. One put away is below the window.
            if (sheet.requireOffset() < window.containerSize.height) sheet.expand()
        }
    }
    return onSizeChanged { height.intValue = it.height }
}

private val SETTLED = 60.milliseconds

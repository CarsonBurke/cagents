package dev.cagents.mobile.android.ui

import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.WindowInsets
import androidx.compose.foundation.layout.WindowInsetsSides
import androidx.compose.foundation.layout.absolutePadding
import androidx.compose.foundation.layout.consumeWindowInsets
import androidx.compose.foundation.layout.only
import androidx.compose.foundation.layout.safeDrawing
import androidx.compose.foundation.layout.windowInsetsPadding
import androidx.compose.material3.adaptive.ExperimentalMaterial3AdaptiveApi
import androidx.compose.material3.adaptive.layout.ListDetailPaneScaffoldRole
import androidx.compose.material3.adaptive.layout.PaneAdaptedValue
import androidx.compose.material3.adaptive.layout.ThreePaneScaffoldRole
import androidx.compose.material3.adaptive.navigation3.LocalListDetailSceneScope
import androidx.compose.runtime.Composable
import androidx.compose.ui.Modifier
import androidx.compose.ui.platform.LocalDensity
import androidx.compose.ui.platform.LocalWindowInfo
import androidx.compose.ui.unit.Dp
import androidx.compose.ui.unit.LayoutDirection

/**
 * Keeps a full-width row's text and controls clear of what takes the
 * window's sides, such as a camera cutout or the navigation bar of a phone on
 * its side, while the row's background still reaches the edge. Put it after
 * the row's background and before its own padding. A pane that doesn't meet
 * the window's edge on a side has those insets consumed ([PaneSides]), so a
 * row there isn't pushed in for a cutout across the screen.
 */
@Composable
fun Modifier.clearOfSides(): Modifier = windowInsetsPadding(WindowInsets.safeDrawing.only(WindowInsetsSides.Horizontal))

/**
 * [clearOfSides] for what is at most [measure] wide and centred in its
 * window, as a bottom sheet is: it keeps clear of only as much of a side's
 * cutout or navigation bar as it reaches, so it stays centred when the window
 * is wider than it.
 */
@Composable
fun Modifier.clearOfSidesCentred(measure: Dp): Modifier {
    val density = LocalDensity.current
    val window = LocalWindowInfo.current.containerSize.width
    val insets = WindowInsets.safeDrawing
    val width = with(density) { measure.roundToPx() }
    val left = overhang(insets.getLeft(density, LayoutDirection.Ltr), window, width)
    val right = overhang(insets.getRight(density, LayoutDirection.Ltr), window, width)
    return with(density) { absolutePadding(left = left.toDp(), right = right.toDp()) }
}

/**
 * How far an [inset] at one side of a [window] reaches into what is at most
 * [measure] wide and centred in it. All in pixels.
 */
internal fun overhang(inset: Int, window: Int, measure: Int): Int =
    (inset - (window - minOf(measure, window)) / 2).coerceAtLeast(0)

/**
 * Where a pane of the list-detail layout meets the other pane rather than the
 * window's edge, beside it: the list's end and the detail's start while both
 * show. Null while the pane takes the whole width.
 */
@OptIn(ExperimentalMaterial3AdaptiveApi::class)
internal fun innerSide(role: ThreePaneScaffoldRole, list: PaneAdaptedValue?, detail: PaneAdaptedValue?): WindowInsetsSides? {
    if (list != PaneAdaptedValue.Expanded || detail != PaneAdaptedValue.Expanded) return null
    return when (role) {
        ListDetailPaneScaffoldRole.List -> WindowInsetsSides.End
        ListDetailPaneScaffoldRole.Detail -> WindowInsetsSides.Start
        else -> null
    }
}

/**
 * [content] as the [role] pane of the list-detail layout. On the side where
 * it meets the other pane, the window's insets belong to that pane: a camera
 * cutout or navigation bar at the far edge of a phone on its side doesn't push
 * this pane's bar, rows or composer in. The content is laid out the same way
 * whichever panes show, so it keeps its state as they come and go.
 */
@OptIn(ExperimentalMaterial3AdaptiveApi::class)
@Composable
fun PaneSides(role: ThreePaneScaffoldRole, content: @Composable () -> Unit) {
    val panes = LocalListDetailSceneScope.current?.scaffoldTransitionScope?.scaffoldStateTransition?.targetState
    val side = innerSide(role, panes?.get(ListDetailPaneScaffoldRole.List), panes?.get(ListDetailPaneScaffoldRole.Detail))
    Box(
        Modifier.consumeWindowInsets(side?.let { WindowInsets.safeDrawing.only(it) } ?: NoInsets),
        propagateMinConstraints = true,
    ) { content() }
}

/** No insets: what a container leaves its content to keep clear of itself. */
internal val NoInsets = WindowInsets(0, 0, 0, 0)

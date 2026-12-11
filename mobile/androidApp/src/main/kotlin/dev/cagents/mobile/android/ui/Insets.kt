package dev.cagents.mobile.android.ui

import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.WindowInsets
import androidx.compose.foundation.layout.WindowInsetsSides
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
 * Where a pane of the list-detail layout meets the other pane rather than the
 * window's edge, beside it: the list's end and the detail's start while both
 * show. Null while the pane takes the whole width.
 */
@OptIn(ExperimentalMaterial3AdaptiveApi::class)
fun innerSide(role: ThreePaneScaffoldRole, list: PaneAdaptedValue?, detail: PaneAdaptedValue?): WindowInsetsSides? {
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

private val NoInsets = WindowInsets(0, 0, 0, 0)

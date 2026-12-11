package dev.cagents.mobile.android.ui

import androidx.compose.foundation.layout.WindowInsetsSides
import androidx.compose.material3.adaptive.ExperimentalMaterial3AdaptiveApi
import androidx.compose.material3.adaptive.layout.ListDetailPaneScaffoldRole
import androidx.compose.material3.adaptive.layout.PaneAdaptedValue
import androidx.compose.ui.Alignment
import kotlin.test.Test
import kotlin.test.assertEquals
import kotlin.test.assertNull

@OptIn(ExperimentalMaterial3AdaptiveApi::class)
class PaneSidesTest {
    private val shown = PaneAdaptedValue.Expanded
    private val hidden = PaneAdaptedValue.Hidden

    @Test
    fun sideBySideEachPaneLeavesTheSideItSharesToTheOther() {
        // A cutout at the list's edge isn't the detail's to avoid, and the
        // reverse: each keeps clear only of the window's edge it meets.
        assertEquals(WindowInsetsSides.End, innerSide(ListDetailPaneScaffoldRole.List, shown, shown))
        assertEquals(WindowInsetsSides.Start, innerSide(ListDetailPaneScaffoldRole.Detail, shown, shown))
    }

    @Test
    fun aPaneAloneMeetsBothEdges() {
        assertNull(innerSide(ListDetailPaneScaffoldRole.List, shown, hidden))
        assertNull(innerSide(ListDetailPaneScaffoldRole.Detail, hidden, shown))
        // Outside the list-detail layout, as before it has said.
        assertNull(innerSide(ListDetailPaneScaffoldRole.Detail, null, null))
        // A pane lifted over or flowed beneath the other meets the edges too.
        assertNull(innerSide(ListDetailPaneScaffoldRole.Detail, shown, PaneAdaptedValue.Levitated(Alignment.Center)))
        assertNull(innerSide(ListDetailPaneScaffoldRole.List, PaneAdaptedValue.Reflowed(ListDetailPaneScaffoldRole.Detail), shown))
    }

    @Test
    fun aCentredSheetKeepsClearOfOnlyWhatReachesIt() {
        // A sheet as wide as the window takes the whole cutout.
        assertEquals(80, overhang(inset = 80, window = 1600, measure = 1600))
        assertEquals(80, overhang(inset = 80, window = 1200, measure = 1600))
        // Centred in a wider window, the margin beside it takes the cutout.
        assertEquals(0, overhang(inset = 80, window = 2400, measure = 1600))
        assertEquals(30, overhang(inset = 80, window = 1700, measure = 1600))
        assertEquals(0, overhang(inset = 0, window = 1600, measure = 1600))
    }
}

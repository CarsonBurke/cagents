package dev.cagents.mobile.android.ui

import androidx.compose.ui.geometry.Offset
import androidx.compose.ui.input.nestedscroll.NestedScrollSource
import androidx.compose.ui.unit.Velocity
import dev.cagents.mobile.client.Suggestion
import kotlin.test.Test
import kotlin.test.assertEquals
import kotlinx.coroutines.test.runTest

class SuggestionsTest {
    @Test
    fun aScreenReaderHearsHowManyFit() {
        fun some(commands: Int, skills: Int) =
            countOf(List(commands) { Suggestion("a", "", "/a", "/a ", skill = false) } + List(skills) { Suggestion("b", "", "/b", "/b ", skill = true) })
        assertEquals("1 command", some(1, 0))
        assertEquals("3 skills", some(0, 3))
        assertEquals("12 commands and 1 skill", some(12, 1))
    }

    @Test
    fun theListHasTheRoomTheTitleLeaves() {
        assertEquals(240, listRoom(room = 300, above = 60, few = 132))
        // Hints that need much of it leave the list half.
        assertEquals(150, listRoom(room = 300, above = 200, few = 132))
        // A small phone has no room for the title and enough of the list.
        assertEquals(132, listRoom(room = 132, above = 48, few = 132))
        assertEquals(0, listRoom(room = 0, above = 60, few = 132))
    }

    @Test
    fun whatScrollingLeavesNeverReachesTheSheet() = runTest {
        val left = Offset(0f, 40f)
        assertEquals(left, KeepsScrolling.onPostScroll(Offset.Zero, left, NestedScrollSource.UserInput))
        assertEquals(Velocity(0f, 900f), KeepsScrolling.onPostFling(Velocity.Zero, Velocity(0f, 900f)))
    }
}

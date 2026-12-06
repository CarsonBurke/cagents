package dev.cagents.mobile.android.ui

import androidx.compose.ui.unit.Dp
import androidx.compose.ui.unit.dp
import kotlin.test.Test
import kotlin.test.assertEquals
import kotlin.test.assertTrue

class DecisionSheetRoomTest {
    private val statusBar = 24.dp
    private val titleBar = 88.dp // the status bar and a title bar

    @Test
    fun aTallScreenLeavesTheTitleAndAGlimpseOfTheConversation() {
        val room = roomFor(height = 860.dp, width = 412.dp, above = titleBar, statusBar = statusBar, screen = 915.dp)
        assertEquals(Fit.Stacked, room.fit)
        assertEquals(860.dp - titleBar - 56.dp, room.limit)
    }

    @Test
    fun whatShowsBelowTheTitleIsKeptInView() {
        val plain = roomFor(height = 860.dp, width = 412.dp, above = titleBar, statusBar = statusBar, screen = 915.dp)
        val banner = roomFor(height = 860.dp, width = 412.dp, above = titleBar + 72.dp, statusBar = statusBar, screen = 915.dp)
        assertEquals(plain.limit - 72.dp, banner.limit)
    }

    @Test
    fun aShortScreenGivesTheSheetAllTheHeightBelowTheTitle() {
        val room = roomFor(height = 380.dp, width = 860.dp, above = titleBar, statusBar = statusBar, screen = 411.dp)
        assertEquals(Fit.Beside, room.fit)
        assertEquals(380.dp - titleBar, room.limit)
        assertEquals(Fit.Tight, roomFor(380.dp, 400.dp, titleBar, statusBar, 411.dp).fit)
    }

    @Test
    fun theKeyboardUpOnItsSideRisesOverTheTitleButNeverTheStatusBar() {
        // Below the title there's less than a line of the request and a note.
        val room = roomFor(height = 190.dp, width = 480.dp, above = titleBar, statusBar = statusBar, screen = 411.dp)
        assertEquals(MIN_ROOM, room.limit)
        assertTrue(room.limit <= 190.dp - statusBar)

        val shorter = roomFor(height = 150.dp, width = 480.dp, above = titleBar, statusBar = statusBar, screen = 411.dp)
        assertEquals(150.dp - statusBar, shorter.limit)
    }

    @Test
    fun theRequestKeepsSomeOfTheSheetHoweverMuchTheAnswersWant() {
        val stacked = roomFor(860.dp, 412.dp, titleBar, statusBar, 915.dp)
        assertEquals(REQUEST_IN_VIEW, stacked.keep(noting = false))
        assertEquals(REQUEST_IN_VIEW, stacked.keep(noting = true))

        val tight = roomFor(300.dp, 400.dp, titleBar, statusBar, 411.dp)
        assertEquals(tight.limit / 2, tight.keep(noting = false))
        // Writing a note, it keeps less, but still some.
        val noting = tight.keep(noting = true)
        assertTrue(noting > 0.dp && noting < tight.limit / 2)

        val keyboard = roomFor(190.dp, 480.dp, titleBar, statusBar, 411.dp)
        assertEquals(keyboard.limit * REQUEST_SHARE, keyboard.keep(noting = true))
    }

    private operator fun Dp.div(by: Int): Dp = this / by.toFloat()
}

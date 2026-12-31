package dev.cagents.mobile.android.ui

import androidx.compose.ui.unit.Dp
import androidx.compose.ui.unit.dp
import dev.cagents.mobile.client.Decision
import dev.cagents.mobile.protocol.Choice
import dev.cagents.mobile.protocol.PendingRequest
import dev.cagents.mobile.protocol.RequestField
import dev.cagents.mobile.protocol.RequestKind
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
        val room = roomFor(height = 200.dp, width = 480.dp, above = titleBar, statusBar = statusBar, screen = 411.dp)
        assertEquals(MIN_ROOM, room.limit)
        assertTrue(room.limit <= 200.dp - statusBar)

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

        // On the shortest sheet the request's headline stays above a note...
        val keyboard = roomFor(200.dp, 480.dp, titleBar, statusBar, 411.dp)
        assertEquals(REQUEST_FLOOR, keyboard.keep(noting = true))
        // ...unless there isn't room for both, when the note takes it all.
        val large = roomFor(147.dp, 880.dp, titleBar, statusBar, 411.dp)
        assertEquals(147.dp - statusBar, large.limit)
        assertEquals(0.dp, large.keep(noting = true))
    }

    @Test
    fun aRequestTooLongForTheSheetKeepsNearlyHalfOfIt() {
        // A small phone with large text, where three answers would leave a plan one line.
        val small = roomFor(616.dp, 360.dp, titleBar, statusBar, 640.dp)
        assertEquals(Fit.Stacked, small.fit)
        assertEquals(REQUEST_IN_VIEW, small.keep(noting = false))
        assertTrue(small.keep(noting = false, crowded = true) > small.limit * 0.4f)
        // The answers keep their own share, and a note its room.
        assertTrue(small.keep(noting = false, crowded = true) < small.limit / 2)
        assertEquals(small.keep(noting = true), small.keep(noting = true, crowded = true))
    }

    @Test
    fun theAnswersLeaveTheRequestItsShareButStayReachable() {
        // A header and the request's share come first.
        assertEquals(1000 - 120 - 250, answersRoom(most = 1000, header = 120, keep = 250))
        // A header too large for both leaves the answers a share of the sheet.
        assertEquals(300, answersRoom(most = 1000, header = 900, keep = 250))
        assertEquals(0, answersRoom(most = 0, header = 0, keep = 250))
    }

    @Test
    fun expandingInLandscapeLeavesACommandAndAnswersInReach() {
        for (height in listOf(240, 340)) {
            val room = expandedRoom(height.dp)
            // Even a two-line title and a row of decision controls scroll
            // with the request. Neither takes height from the buttons.
            assertEquals(Fit.Tight, room.fit)
            val keep = room.keep(noting = false, crowded = true).value.toInt()
            val answers = answersRoom(height, header = 0, keep)
            // At 150% text allow 30dp for the reading hint in the request,
            // and 38dp for More answers, a divider and padding below it.
            assertTrue(height - answers - 30 >= 48)
            assertTrue(answers - 38 - 9 - 24 >= 48)
        }
        assertEquals(Fit.Stacked, expandedRoom(700.dp).fit)
    }

    @Test
    fun aLongHeaderLeavesTheRequestAndItsAnswersTheirShare() {
        for (most in listOf(300, 640, 1000, 2000)) {
            val header = headerRoom(most)
            val keep = minOf(250, (most * REQUEST_SHARE).toInt())
            val answers = answersRoom(most, header, keep)
            assertTrue(header + answers + minOf(keep, most - header - answers) <= most, "most=$most")
            assertTrue(most - header - answers > 0, "the request's body keeps some of $most")
        }
    }

    @Test
    fun aNoteWithTheWholeSheetNamesWhatItRefuses() {
        val deny = Choice("deny", "Deny")
        val command = PendingRequest(
            id = "1",
            kind = RequestKind.Approval,
            title = "Claude: Bash",
            description = "```sh\ncargo publish\n```",
            actions = listOf(Choice("allow", "Allow once"), deny),
        )
        assertEquals("Deny: cargo publish", refusalLine(Decision(command), deny))
    }

    @Test
    fun aQuestionOpensTheWebPagesItNamesAndNothingElse() {
        val question = PendingRequest(
            id = "1",
            kind = RequestKind.Question,
            title = "Claude has a question",
            description = "Claude is waiting for your answers.",
            fields = listOf(
                RequestField(
                    id = "layout",
                    label = "Use [this layout](https://a.example/one)?",
                    choices = listOf(
                        Choice("yes", "Yes", "As in https://a.example/one."),
                        Choice("no", "No", "Keep https://a.example/two, see [the file](/etc/hosts)"),
                    ),
                ),
            ),
        )
        assertEquals(listOf("https://a.example/one", "https://a.example/two"), questionAddresses(Decision(question)))
        assertEquals(emptyList(), questionAddresses(Decision(question.copy(kind = RequestKind.Approval))))
    }

    private operator fun Dp.div(by: Int): Dp = this / by.toFloat()
}

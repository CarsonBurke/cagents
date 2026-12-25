package dev.cagents.mobile.android

import dev.cagents.mobile.android.ui.AnswerEnd
import dev.cagents.mobile.android.ui.DecisionSheetState
import dev.cagents.mobile.android.ui.LeftAnswer
import dev.cagents.mobile.android.ui.asSentence
import dev.cagents.mobile.android.ui.atEnd
import dev.cagents.mobile.android.ui.moreBelow
import dev.cagents.mobile.client.FieldValue
import dev.cagents.mobile.protocol.PendingRequest
import dev.cagents.mobile.protocol.RequestField
import dev.cagents.mobile.protocol.RequestKind
import kotlin.test.Test
import kotlin.test.assertEquals
import kotlin.test.assertFalse
import kotlin.test.assertTrue

class DecisionSheetStateTest {
    private val question = PendingRequest("platforms", RequestKind.Question)
    private val approval = PendingRequest("release", RequestKind.Approval)
    private val requests = listOf(question, approval)

    @Test
    fun theSheetOpensOnTheRequestTheListsName() {
        // Attention says the agent wants approval; the question came first.
        val state = DecisionSheetState(selected = null)
        assertEquals("release", state.opening(requests, leading = "release"))
        // Without a name from the lists, as from an older computer, the first.
        assertEquals("platforms", state.opening(requests, leading = null))
    }

    @Test
    fun whatIsInFrontStaysWhenAnotherRequestLeads() {
        val state = DecisionSheetState(selected = null)
        state.open("platforms")
        assertEquals("platforms", state.opening(requests, leading = "release"))
        assertEquals(question, state.current(requests))
        // Once it's answered and gone, the named one comes next.
        assertEquals("release", state.opening(listOf(approval), leading = "release"))
    }

    @Test
    fun aNameArrivingAfterTheRequestsStillOpensOnIt() {
        // Started from a notification: the conversation came before the list.
        val state = DecisionSheetState(selected = null)
        state.keepInFront(requests, leading = null)
        assertEquals(question, state.current(requests))
        state.keepInFront(requests, leading = "release")
        assertEquals(approval, state.current(requests))
        // Pinned now: a later request that leads doesn't move it.
        val newer = PendingRequest("deploy", RequestKind.Approval)
        state.keepInFront(requests + newer, leading = "deploy")
        assertEquals(approval, state.current(requests + newer))
    }

    @Test
    fun aRequestThatChangesIsReadToItsEndAgain() {
        val state = DecisionSheetState(selected = null)
        assertFalse(state.readToEnd(approval))
        state.noteEnd(approval)
        assertTrue(state.readToEnd(approval))
        assertFalse(state.readToEnd(question))
        assertFalse(state.readToEnd(approval.copy(description = "Something else")))
        // One answered and gone is forgotten, so a later one of its ID starts over.
        state.keepOnly(listOf(question))
        assertFalse(state.readToEnd(approval))
    }

    private val asked = PendingRequest("ask", RequestKind.Question, fields = listOf(RequestField("where"), RequestField("key", secret = true)))

    private fun writing(left: MutableList<String>) = DecisionSheetState(selected = null).apply {
        onLeft = { left += it.text }
        keepOnly(listOf(asked, approval))
        setAnswers("ask", mapOf("where" to FieldValue(typed = "In the "), "key" to FieldValue(typed = "hunter2")))
        setNote("release", "Not before")
        setNoting("release", "deny")
    }

    @Test
    fun whatWasTypedOutlivesAQuestionSettledElsewhere() {
        val left = mutableListOf<String>()
        val state = writing(left)
        state.keepOnly(listOf(asked, approval))
        assertEquals(emptyList(), left)
        state.keepOnly(emptyList())
        // The secret isn't among it.
        assertEquals(listOf("In the", "Not before"), left)
        state.keepOnly(emptyList())
        assertEquals(2, left.size)
    }

    @Test
    fun anAnswerThatWasSentIsNotKept() {
        val left = mutableListOf<String>()
        val state = writing(left)
        // Taken before and after the computer stopped waiting for it.
        state.sends("ask", "submit")
        state.sent("ask", AnswerEnd.Taken)
        state.sends("release", "deny")
        state.keepOnly(emptyList())
        state.sent("release", AnswerEnd.Taken)
        assertEquals(emptyList(), left)
    }

    @Test
    fun anAnswerAnotherDeviceBeatIsKeptOnceTheComputerRefusesIt() {
        val left = mutableListOf<String>()
        val state = writing(left)
        state.sends("ask", "submit")
        state.keepOnly(listOf(approval))
        assertEquals(emptyList(), left)
        state.sent("ask", AnswerEnd.NotTaken)
        assertEquals(listOf("In the"), left)
        // One that failed while it still waits can be sent again from the sheet.
        state.sends("release", "deny")
        state.sent("release", AnswerEnd.NotTaken)
        assertEquals("Not before", state.noteFor("release"))
        assertEquals(1, left.size)
    }

    @Test
    fun anAnswerThatMayHaveArrivedIsKeptAsSuch() {
        val left = mutableListOf<LeftAnswer>()
        val state = writing(mutableListOf()).apply { onLeft = { left += it } }
        // The question goes after the connection did, and before.
        state.sends("ask", "submit")
        state.sent("ask", AnswerEnd.InDoubt)
        state.sends("release", "deny")
        state.keepOnly(emptyList())
        state.sent("release", AnswerEnd.InDoubt)
        assertEquals(listOf(LeftAnswer("In the", inDoubt = true), LeftAnswer("Not before", inDoubt = true)), left)
        // A later question of the same ID starts over.
        state.keepOnly(listOf(asked))
        state.setAnswers("ask", mapOf("where" to FieldValue(typed = "Here")))
        state.keepOnly(emptyList())
        assertEquals(LeftAnswer("Here"), left.last())
    }

    @Test
    fun aNotePutAsideIsNotKept() {
        val left = mutableListOf<String>()
        val state = writing(left)
        state.setNoting("release", null)
        state.keepOnly(listOf(asked))
        assertEquals(emptyList(), left)
    }

    @Test
    fun theEndIsInViewOnlyOnceLaidOutAndScrolledTo() {
        assertFalse(atEnd(0, Int.MAX_VALUE), "not measured yet")
        assertFalse(atEnd(0, 40))
        assertTrue(atEnd(40, 40))
        assertTrue(atEnd(0, 0), "all of it fits")
    }

    @Test
    fun theLineBeneathSaysHowMuchIsLeft() {
        assertEquals("", moreBelow(0, held = 0, files = 1))
        assertEquals("One more line. Scroll to read it.", moreBelow(1, held = 0, files = 0))
        assertEquals("About 50 more lines. Scroll to read the rest.", moreBelow(47, held = 0, files = 1))
        assertEquals("Scroll to see all 3 files.", moreBelow(47, held = 0, files = 3))
        // Held back, the rest is still missing at the end of the sheet.
        assertEquals("About 280 more lines. Show all of them to read the rest.", moreBelow(0, held = 280, files = 1))
    }

    @Test
    fun aHeadlineReadAloudEndsBeforeWhatFollowsIt() {
        assertEquals("Codex wants to run a command.", asSentence("Codex wants to run a command"))
        assertEquals("Approve the plan?", asSentence("Approve the plan?"))
        assertEquals("", asSentence(""))
    }
}

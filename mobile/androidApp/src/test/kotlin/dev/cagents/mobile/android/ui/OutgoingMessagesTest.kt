package dev.cagents.mobile.android.ui

import dev.cagents.mobile.android.data.Draft
import dev.cagents.mobile.android.data.DraftFile
import dev.cagents.mobile.client.Conversation
import dev.cagents.mobile.protocol.ConversationState
import dev.cagents.mobile.protocol.Item
import dev.cagents.mobile.protocol.ItemBody
import dev.cagents.mobile.protocol.QueuedMessage
import dev.cagents.mobile.protocol.Role
import kotlinx.coroutines.Job
import kotlin.test.Test
import kotlin.test.assertEquals
import kotlin.test.assertFalse
import kotlin.test.assertNotNull
import kotlin.test.assertNull
import kotlin.test.assertTrue

private const val S = "session"

/** A message outliving the screen it was sent from. */
class OutgoingMessagesTest {
    private val outgoing = OutgoingMessages()
    private val draft = Draft("Look at the log")

    /** A message box, as a conversation's screen has it. */
    private class Screen(var box: Draft = Draft()) : WritingScreen {
        override fun takeOff(sent: Draft) {
            box = box.after(sent) ?: box
        }

        override fun putBack(unsent: Draft) {
            box = unsent.followedBy(box)
        }
    }

    private fun sending(session: String) = outgoing.going(session) != null

    @Test
    fun aMessageLeavesTheBoxAtOnceAndWhatIsWrittenSinceIsAnother() {
        val screen = Screen(draft)
        outgoing.opened(S, screen)
        assertTrue(outgoing.begin(S, draft))
        assertEquals(Draft(), screen.box)
        // The same again, on purpose.
        screen.box = draft
        assertFalse(outgoing.begin(S, draft), "one goes at a time")
        outgoing.ended(S, delivered = true)
        assertEquals(draft, screen.box)
        assertTrue(outgoing.begin(S, draft))
    }

    @Test
    fun aMessageNotDeliveredGoesBackAheadOfWhatWasWrittenSince() {
        val screen = Screen(draft)
        outgoing.opened(S, screen)
        outgoing.begin(S, draft)
        screen.box = Draft("And the tests")
        outgoing.ended(S, delivered = false)
        assertEquals(Draft("Look at the log\n\nAnd the tests"), screen.box)
        assertNull(outgoing.message(S))
    }

    @Test
    fun aScreenOpenedMeanwhileShowsTheMessageAndCantSendAnother() {
        val first = Screen(draft)
        outgoing.opened(S, first)
        outgoing.begin(S, draft)
        outgoing.progress(S, 0.5f)
        outgoing.closed(S, first)

        val second = Screen()
        outgoing.opened(S, second)
        assertEquals(draft, outgoing.message(S)?.draft)
        assertEquals(0.5f, outgoing.message(S)?.filesSent)
        assertFalse(outgoing.begin(S, draft))
        assertTrue(outgoing.begin("other", draft))

        outgoing.ended(S, delivered = false)
        assertEquals(draft, second.box)
        assertEquals(Draft(), first.box, "gone, it has nothing to say of the draft")
    }

    /** The person sends what a lost message begins with. */
    @Test
    fun whatArrivedFromAnEarlierTryDoesNotComeBack() {
        val both = draft.followedBy(Draft("And the tests"))
        val screen = Screen(both)
        outgoing.opened(S, screen)
        outgoing.begin(S, both)
        outgoing.arrived(S, draft)
        outgoing.ended(S, delivered = false)
        assertEquals(Draft("And the tests"), screen.box)

        screen.box = both
        outgoing.arrived(S, draft)
        assertEquals(Draft("And the tests"), screen.box, "nor stay, with nothing on its way")
    }

    /** As when the chat moves to another account while its message is on its way. */
    @Test
    fun aMessageGoesAlongWithItsConversation() {
        val first = Screen(draft)
        val second = Screen()
        val job = Job()
        outgoing.opened(S, first)
        outgoing.begin(S, draft)
        outgoing.stoppedBy(S, job)
        outgoing.progress(S, 0.2f)
        outgoing.moved(S, "moved")
        outgoing.moved("moved", "again")

        outgoing.opened("again", second)
        outgoing.closed(S, first)
        assertTrue(sending("again"))
        assertFalse(outgoing.begin("again", draft), "it isn't sent twice")
        // Whoever sends it still knows the conversation as it was.
        outgoing.progress(S, 0.7f)
        assertEquals(0.7f, outgoing.message("again")?.filesSent)
        outgoing.cancel("again")
        assertTrue(job.isCancelled)

        outgoing.ended(S, delivered = false)
        assertEquals(draft, second.box)
        assertFalse(sending("again"))
        assertFalse(sending(S))
    }

    @Test
    fun aConversationCanGoBackToTheSessionItCameFrom() {
        outgoing.begin(S, draft)
        outgoing.moved(S, "moved")
        outgoing.moved("moved", S)
        assertTrue(sending(S))
        assertTrue(sending("moved"))
        outgoing.ended(S, delivered = false)
        assertFalse(sending("moved"))
    }

    @Test
    fun onlyFilesOnTheirWayCanBeStopped() {
        val job = Job()
        outgoing.begin(S, draft.copy(files = listOf(DraftFile("id", "build.log", 3, "digest"))))
        outgoing.stoppedBy(S, job)
        outgoing.progress(S, 1f)
        outgoing.progress(S, null)
        assertNull(outgoing.message(S)?.filesSent)
        assertFalse(outgoing.cancel(S))
        assertFalse(job.isCancelled)
        outgoing.progress(S, 0f)
        assertTrue(outgoing.cancel(S))
        assertTrue(job.isCancelled)
    }

    private fun said(id: String, text: String, role: Role = Role.User) = Item(id, role, ItemBody.Text(text))

    @Test
    fun theChatShowsTheMessageOnceItHasOneLikeItThatIsNew() {
        val before = Conversation(S, items = listOf(said("1", "Look at the log"), said("2", "It is long", Role.Assistant)))
        outgoing.begin(S, draft, before)
        val message = assertNotNull(outgoing.message(S))
        fun Conversation.with(vararg items: Item) = copy(items = this.items + items)

        assertFalse(message.shownIn(before), "the same was said before")
        assertFalse(message.shownIn(before.copy(items = listOf(said("0", "Look at the log")) + before.items)), "earlier items were loaded")
        assertFalse(message.shownIn(before.with(said("3", "From the desk"))))
        assertFalse(message.shownIn(before.with(said("3", "Look at the log", Role.Assistant))))
        assertTrue(message.shownIn(before.with(said("3", "Look at the log"))))
        assertTrue(message.shownIn(before.copy(state = ConversationState(queued = listOf(QueuedMessage("q", "Look at the log"))))))

        // The computer has it, and may spell it another way.
        outgoing.ended(S, delivered = true)
        assertFalse(message.shownIn(before))
        assertTrue(message.shownIn(before.with(said("3", "\$logs Look"))))
    }

    @Test
    fun aDeliveredMessageStaysUntilItsChatShowsItOrAnotherGoes() {
        outgoing.begin(S, draft)
        val first = assertNotNull(outgoing.message(S))
        outgoing.ended(S, delivered = true)
        assertEquals(first, outgoing.message(S))
        assertFalse(sending(S))

        outgoing.begin(S, Draft("And the tests"))
        outgoing.shown(S, first)
        assertTrue(sending(S), "the next is not the one shown")
        outgoing.ended(S, delivered = true)
        outgoing.shown(S, assertNotNull(outgoing.message(S)))
        assertNull(outgoing.message(S))
    }
}

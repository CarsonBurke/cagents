package dev.cagents.mobile.android.ui

import dev.cagents.mobile.android.data.Draft
import dev.cagents.mobile.android.data.DraftFile
import dev.cagents.mobile.client.Conversation
import dev.cagents.mobile.protocol.ConversationState
import dev.cagents.mobile.protocol.Item
import dev.cagents.mobile.protocol.ItemBody
import dev.cagents.mobile.protocol.QueuedMessage
import dev.cagents.mobile.protocol.Role
import kotlinx.coroutines.ExperimentalCoroutinesApi
import kotlinx.coroutines.Job
import kotlinx.coroutines.flow.MutableStateFlow
import kotlinx.coroutines.launch
import kotlinx.coroutines.test.advanceTimeBy
import kotlinx.coroutines.test.runCurrent
import kotlinx.coroutines.test.runTest
import kotlin.test.Test
import kotlin.test.assertEquals
import kotlin.test.assertFalse
import kotlin.test.assertNotNull
import kotlin.test.assertNull
import kotlin.test.assertTrue
import kotlin.time.Duration.Companion.seconds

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
        assertNull(outgoing.going(S))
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
        assertEquals(draft, outgoing.going(S)?.draft)
        assertEquals(0.5f, outgoing.going(S)?.filesSent)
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
        assertEquals(0.7f, outgoing.going("again")?.filesSent)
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
        assertNull(outgoing.going(S)?.filesSent)
        assertFalse(outgoing.cancel(S))
        assertFalse(job.isCancelled)
        outgoing.progress(S, 0f)
        assertTrue(outgoing.cancel(S))
        assertTrue(job.isCancelled)
    }

    private fun said(id: String, text: String, role: Role = Role.User) = Item(id, role, ItemBody.Text(text))

    private val before = Conversation(S, items = listOf(said("1", "Look at the log"), said("2", "It is long", Role.Assistant)))

    private fun Conversation.with(vararg items: Item) = copy(items = this.items + items)
    private fun Conversation.queueing(vararg queued: QueuedMessage) = copy(state = ConversationState(queued = queued.toList()))

    /** The words of what [chat] doesn't show yet. */
    private fun unshown(chat: Conversation) = outgoing.unshown(S, chat).map { it.draft.text }

    /** Sends [text] to the chat as [chat] has it; the computer has it. */
    private fun deliver(text: String, chat: Conversation): OutgoingMessage {
        assertTrue(outgoing.begin(S, Draft(text), chat))
        return assertNotNull(outgoing.going(S)).also { outgoing.ended(S, delivered = true) }
    }

    @Test
    fun theChatShowsTheMessageOnceItHasOneLikeItThatIsNew() {
        outgoing.begin(S, draft, before)
        val waits = listOf(draft.text)
        assertEquals(waits, unshown(before), "the same was said before")
        assertEquals(waits, unshown(before.copy(items = listOf(said("0", "Look at the log")) + before.items)), "earlier items were loaded")
        assertEquals(waits, unshown(before.with(said("3", "From the desk"))))
        assertEquals(waits, unshown(before.with(said("3", "Look at the log", Role.Assistant))))
        assertEquals(emptyList(), unshown(before.with(said("3", "Look at the log"))))
        assertEquals(emptyList(), unshown(before.queueing(QueuedMessage("q", "Look at the log"))))

        // The computer has it, and may spell it another way.
        outgoing.ended(S, delivered = true)
        assertEquals(waits, unshown(before))
        assertEquals(emptyList(), unshown(before.with(said("3", "\$logs Look"))))
    }

    @Test
    fun eachOfTwoAlikeWaitsForACopyOfItsOwn() {
        val first = deliver("continue", before)
        outgoing.begin(S, Draft("continue"), before)
        val second = outgoing.going(S)
        assertEquals(listOf("continue", "continue"), unshown(before))
        val one = before.with(said("3", "continue"))
        assertEquals(listOf(second), outgoing.unshown(S, one))
        outgoing.shown(S, first, one)
        assertEquals(listOf(second), outgoing.unshown(S, one), "the copy stays the first's")
        assertEquals(emptyList(), unshown(one.with(said("4", "continue"))))
    }

    @Test
    fun aQueuedMessageWhoseTurnComesIsNotTheOneSentAfterIt() {
        val first = deliver("continue", before)
        outgoing.begin(S, Draft("continue"), before)
        val queued = before.queueing(QueuedMessage("q", "continue"))
        outgoing.shown(S, first, queued)
        assertEquals(listOf("continue"), unshown(queued))
        val started = before.with(said("3", "continue"))
        assertEquals(listOf("continue"), unshown(started))
        assertEquals(emptyList(), unshown(started.queueing(QueuedMessage("r", "continue"))))
    }

    @Test
    fun aMessageSentWhileOneLikeItWasQueuedShowsOnceBothHaveTheirTurn() {
        val first = deliver("continue", before)
        outgoing.begin(S, Draft("continue"), before.queueing(QueuedMessage("q", "continue")))
        val started = before.with(said("3", "continue"))
        assertEquals(listOf("continue"), unshown(started))
        outgoing.shown(S, first, started)
        assertEquals(listOf("continue"), unshown(started))
        assertEquals(emptyList(), unshown(started.with(said("4", "continue"))))
    }

    @Test
    fun aCommandThatNeverShowsDoesNotTakeTheNextMessagesCopy() {
        deliver("/compact", before)
        deliver("And the tests", before)
        assertEquals(listOf("/compact"), unshown(before.with(said("3", "And the tests"))))
    }

    @OptIn(ExperimentalCoroutinesApi::class)
    @Test
    fun aDeliveredMessageIsGivenTimeToShowOnlyWhileItsChatIsUpToDate() = runTest {
        val shown = MutableStateFlow<Boolean?>(false)
        val waiting = launch { untilShown(shown) }
        advanceTimeBy(4.seconds)
        shown.value = null
        advanceTimeBy(60.seconds)
        shown.value = false
        advanceTimeBy(4.seconds)
        assertTrue(waiting.isActive, "the connection was gone")
        advanceTimeBy(2.seconds)
        assertTrue(waiting.isCompleted)

        shown.value = null
        val next = launch { untilShown(shown) }
        runCurrent()
        shown.value = true
        runCurrent()
        assertTrue(next.isCompleted)
    }

    @Test
    fun aDeliveredMessageStaysWhileTheNextGoes() {
        val first = deliver("Look at the log", before)
        assertFalse(sending(S))
        outgoing.begin(S, Draft("And the tests"), before)
        assertEquals(listOf("Look at the log", "And the tests"), unshown(before))

        outgoing.ended(S, delivered = false)
        assertEquals(listOf("Look at the log"), unshown(before))
        outgoing.shown(S, first, before)
        assertEquals(emptyList(), unshown(before))
    }
}

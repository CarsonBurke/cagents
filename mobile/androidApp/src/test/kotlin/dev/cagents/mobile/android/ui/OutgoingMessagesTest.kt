package dev.cagents.mobile.android.ui

import dev.cagents.mobile.android.data.Draft
import kotlinx.coroutines.Job
import kotlin.test.Test
import kotlin.test.assertEquals
import kotlin.test.assertFalse
import kotlin.test.assertNull
import kotlin.test.assertTrue

private const val S = "session"

/** A message outliving the screen it was sent from. */
class OutgoingMessagesTest {
    private val outgoing = OutgoingMessages()
    private val draft = Draft("Look at the log")

    /** Drafts taken off a screen, and whether Send was still held then. */
    private val taken = mutableListOf<Triple<String, Draft, Boolean>>()

    private fun screen(name: String): (Draft) -> Unit = { taken += Triple(name, it, outgoing.sending(S)) }

    @Test
    fun aScreenOpenedMeanwhileShowsTheMessageAndCantSendItAgain() {
        val first = screen("first")
        outgoing.opened(S, first)
        assertTrue(outgoing.begin(S, draft))
        outgoing.progress(S, 0.5f)
        outgoing.closed(S, first)

        outgoing.opened(S, screen("second"))
        assertTrue(outgoing.sending(S))
        assertEquals(0.5f, outgoing.filesSent(S))
        assertFalse(outgoing.begin(S, draft))
        assertTrue(outgoing.begin("other", draft))

        outgoing.ended(S, delivered = true)
        assertEquals(listOf(Triple("second", draft, true)), taken)
        assertFalse(outgoing.sending(S))
        assertTrue(outgoing.begin(S, Draft("And this")))
    }

    @Test
    fun theLastScreenToGoTakesTheDraftOffWhatItKept() {
        val first = screen("first")
        outgoing.opened(S, first)
        outgoing.begin(S, draft)
        outgoing.closed(S, first)
        outgoing.ended(S, delivered = true)
        assertEquals(listOf("first"), taken.map { it.first })
    }

    @Test
    fun aMessageNotDeliveredStaysADraft() {
        outgoing.opened(S, screen("first"))
        outgoing.begin(S, draft)
        outgoing.ended(S, delivered = false)
        assertEquals(emptyList(), taken)
        assertFalse(outgoing.sending(S))
    }

    /** As when the chat moves to another account while its message is on its way. */
    @Test
    fun aMessageGoesAlongWithItsConversation() {
        val first = screen("first")
        val second = screen("second")
        val job = Job()
        outgoing.opened(S, first)
        outgoing.begin(S, draft)
        outgoing.stoppedBy(S, job)
        outgoing.progress(S, 0.2f)
        outgoing.moved(S, "moved")
        outgoing.moved("moved", "again")

        outgoing.opened("again", second)
        outgoing.closed(S, first)
        assertTrue(outgoing.sending("again"))
        assertFalse(outgoing.begin("again", draft), "it isn't sent twice")
        // Whoever sends it still knows the conversation as it was.
        outgoing.progress(S, 0.7f)
        assertEquals(0.7f, outgoing.filesSent("again"))
        outgoing.cancel("again")
        assertTrue(job.isCancelled)

        outgoing.ended(S, delivered = true)
        assertEquals(listOf("second"), taken.map { it.first })
        assertFalse(outgoing.sending("again"))
        assertFalse(outgoing.sending(S))
    }

    @Test
    fun aConversationCanGoBackToTheSessionItCameFrom() {
        outgoing.begin(S, draft)
        outgoing.moved(S, "moved")
        outgoing.moved("moved", S)
        assertTrue(outgoing.sending(S))
        assertTrue(outgoing.sending("moved"))
        outgoing.ended(S, delivered = false)
        assertFalse(outgoing.sending("moved"))
    }

    @Test
    fun onlyFilesOnTheirWayCanBeStopped() {
        val job = Job()
        outgoing.begin(S, draft)
        outgoing.stoppedBy(S, job)
        outgoing.progress(S, 1f)
        outgoing.progress(S, null)
        assertNull(outgoing.filesSent(S))
        outgoing.cancel(S)
        assertFalse(job.isCancelled)
        outgoing.progress(S, 0f)
        outgoing.cancel(S)
        assertTrue(job.isCancelled)
    }
}

package dev.cagents.mobile.android.ui

import dev.cagents.mobile.protocol.Activity
import dev.cagents.mobile.protocol.SavedConversation
import dev.cagents.mobile.protocol.Session
import kotlin.test.Test
import kotlin.test.assertEquals
import kotlin.test.assertNull

class LastWordsTest {
    private val ended = 1_700_000_100_000
    private val session = Session("s", activity = Activity.Idle, activeAt = ended)

    private fun chat(at: Long, reply: String? = "The totals add up now.") =
        SavedConversation("c", "claude", "Claude Code", updatedAt = at, lastReply = reply, session = "s")

    @Test
    fun aFinishedAgentsCardHasWhatItSaidAtTheEnd() {
        assertEquals("The totals add up now.", lastWords(session, chat(ended)))
        // A line written once the turn was over doesn't make its reply an old one.
        assertEquals("The totals add up now.", lastWords(session, chat(ended - 1_000)))
    }

    @Test
    fun anEarlierTurnsWordsArentShownAsThisOnes() {
        assertNull(lastWords(session, chat(ended - 60_000)))
        assertNull(lastWords(session.copy(activity = Activity.Working), chat(ended)))
        assertNull(lastWords(session.copy(activeAt = null), chat(ended)))
        assertNull(lastWords(session, chat(ended, reply = " ")))
        assertNull(lastWords(session, null))
    }
}

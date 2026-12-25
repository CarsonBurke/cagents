package dev.cagents.mobile.android.ui

import dev.cagents.mobile.protocol.SavedConversation
import kotlin.test.Test
import kotlin.test.assertEquals

class LastRepliesTest {
    private val now = 1_700_000_000_000
    private val card = listOf("notice")
    private val silent = mapOf(card to "s")

    private fun chat(at: Long, reply: String? = "The totals add up now.", session: String? = "s") =
        SavedConversation("c", "claude", "Claude Code", updatedAt = at, lastReply = reply, session = session)

    private fun said(chat: SavedConversation, began: Long? = now) = repliesIn(listOf(chat), silent, began)[card]?.reply

    @Test
    fun aFinishedAgentsCardHasWhatItSaid() {
        // It finished as the phone looked, or well before.
        assertEquals("The totals add up now.", said(chat(now - 500)))
        assertEquals("The totals add up now.", said(chat(now - 3_600_000)))
        assertEquals(mapOf(card to Said("The totals add up now.", now)), repliesIn(listOf(chat(now)), silent, now))
    }

    @Test
    fun wordsThatMayBeAnEarlierTurnsWaitForAnAnswerThatCantBe() {
        assertEquals(null, said(chat(now - 15_000)))
        assertEquals("The totals add up now.", said(chat(now - 15_000), began = null))
    }

    @Test
    fun aReplySetInParagraphsAndListsRunsOn() {
        assertEquals("Done Cut to 180 words. Free says what it holds.", said(chat(now, reply = "## Done\n\nCut to 180 words.\n\n- **Free** says what\n  it holds.")))
    }

    @Test
    fun onlyItsOwnNewestChatSpeaksForASession() {
        assertEquals(null, said(chat(now, session = "t")))
        assertEquals(null, said(chat(now, session = null)))
        assertEquals(null, said(chat(now, reply = " ")))
        val both = repliesIn(listOf(chat(now), chat(now - 3_600_000, reply = "Before.")), silent, now)
        assertEquals("The totals add up now.", both[card]?.reply)
    }
}

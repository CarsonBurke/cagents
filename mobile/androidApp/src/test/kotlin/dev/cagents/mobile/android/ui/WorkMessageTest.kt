package dev.cagents.mobile.android.ui

import dev.cagents.mobile.protocol.Session
import dev.cagents.mobile.protocol.Surface as SessionSurface
import dev.cagents.mobile.protocol.WorkItem
import dev.cagents.mobile.protocol.WorkPullRequest
import kotlin.test.Test
import kotlin.test.assertEquals
import kotlin.test.assertNotEquals
import kotlin.test.assertNull

class WorkMessageTest {
    @Test
    fun aMessageGoesOnlyToChatsStillThere() {
        val chat = Session("chat", watchable = true)
        val sessions = listOf(chat, chat.copy(id = "gone", exited = true), chat.copy(id = "terminal", surface = SessionSurface.Terminal), chat.copy(id = "unread", watchable = false))
        assertEquals(listOf("chat"), messageable(sessions).map { it.id })
    }

    @Test
    fun anAgentWithSeveralPiecesOfWorkIsToldWhichIsMeant() {
        val one = WorkItem("a", branch = "tiles", pullRequest = WorkPullRequest(12), sessions = listOf("s"))
        val other = WorkItem("b", branch = "maps", sessions = listOf("s", "t"))
        assertNull(namesWork(one, "s", listOf(one)))
        assertNull(namesWork(other, "t", listOf(one, other)))
        assertEquals("#12: ", namesWork(one, "s", listOf(one, other)))
        assertEquals("maps: ", namesWork(other, "s", listOf(one, other)))
    }

    @Test
    fun aChatAboutAPieceOfWorkKeepsItsOwnDraft() {
        val plain = NewWorkTarget("1", "p")
        val about = NewWorkTarget("2", "p", about = "https://example.com/pull/7")
        assertEquals("new-chat", plain.draft)
        assertNotEquals(plain.draft, about.draft)
        assertNotEquals(about.draft, about.copy(about = "https://example.com/pull/8").draft)
        assertEquals("new-chat/c1", NewWorkTarget("3", "p", "c1").draft)
    }
}

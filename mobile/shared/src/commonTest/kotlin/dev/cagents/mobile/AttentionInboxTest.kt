package dev.cagents.mobile

import dev.cagents.mobile.client.Ask
import dev.cagents.mobile.client.AttentionInbox
import dev.cagents.mobile.protocol.Activity
import dev.cagents.mobile.protocol.Notice
import dev.cagents.mobile.protocol.NoticeKind
import dev.cagents.mobile.protocol.RequestKind
import dev.cagents.mobile.protocol.Session
import dev.cagents.mobile.protocol.WaitingFor
import kotlin.test.Test
import kotlin.test.assertEquals
import kotlin.test.assertFalse
import kotlin.test.assertTrue

class AttentionInboxTest {
    private fun session(
        id: String,
        activity: Activity,
        at: Long = 0,
        waitingFor: WaitingFor? = null,
        failure: String? = null,
    ) = Session(id = id, lineage = "L$id", activity = activity, activeAt = at, waitingFor = waitingFor, failure = failure)

    @Test
    fun saysWhatEachWaitingSessionAsks() {
        val sessions = listOf(
            session("approve", Activity.Waiting, 4),
            session("question", Activity.Waiting, 3, WaitingFor.Question),
            session("plan", Activity.Waiting, 2, WaitingFor.Plan),
            session("reply", Activity.Waiting, 1),
        )
        val notices = listOf(
            Notice(
                id = "n1",
                kind = NoticeKind.Waiting,
                asks = true,
                title = "Agent needs your attention",
                session = "approve",
                preview = "cargo test --workspace",
                request = RequestKind.Approval,
            ),
        )
        val inbox = AttentionInbox.of(sessions, notices)
        assertEquals(
            listOf(Ask.Approval, Ask.Question, Ask.Plan, Ask.Reply),
            inbox.needsYou.map { it.ask },
        )
        assertEquals("cargo test --workspace", inbox.needsYou.first().detail)
        assertEquals(4, inbox.count)
        // Clearing a request still waiting would only hide its notice.
        assertFalse(inbox.needsYou.first().clearable)
    }

    @Test
    fun listsFailuresThenWhatFinishedEachClearable() {
        val sessions = listOf(
            session("ok", Activity.Idle, 1),
            session("broke", Activity.Idle, 2),
            session("limited", Activity.Idle, 3, failure = "Usage limit reached"),
            session("again", Activity.Working, 4),
        )
        val notices = listOf(
            Notice(id = "f", kind = NoticeKind.Failed, title = "Agent failed", session = "broke", preview = "Tests failed"),
            Notice(id = "s", kind = NoticeKind.Succeeded, title = "Agent finished", session = "ok"),
            // Working again: past its outcome.
            Notice(id = "w", kind = NoticeKind.Succeeded, title = "Agent finished", session = "again"),
        )
        val inbox = AttentionInbox.of(sessions, notices)
        assertTrue(inbox.needsYou.isEmpty())
        assertEquals(listOf("problem/limited", "notice/f"), inbox.failed.map { it.key })
        assertEquals("Usage limit reached", inbox.failed[0].detail)
        assertEquals("Tests failed", inbox.failed[1].detail)
        assertFalse(inbox.failed[0].clearable)
        assertTrue(inbox.failed[1].clearable)
        assertEquals(listOf("notice/s"), inbox.finished.map { it.key })
        assertEquals(listOf("s"), inbox.finished.single().notices)
        assertEquals(0, inbox.count)
    }

    @Test
    fun newsIsUnseenUntilLookedAt() {
        val sessions = listOf(session("ok", Activity.Idle, 1), session("broke", Activity.Idle, 2))
        val notices = listOf(
            Notice(id = "done", kind = NoticeKind.Succeeded, asks = false, title = "Finished", session = "ok"),
            Notice(id = "fail", kind = NoticeKind.Failed, asks = false, title = "Failed", session = "broke"),
        )
        val inbox = AttentionInbox.of(sessions, notices)
        assertEquals(setOf("done", "fail"), inbox.news)
        assertTrue(inbox.unseen(seen = emptySet()))
        assertTrue(inbox.unseen(seen = setOf("done")))
        assertFalse(inbox.unseen(seen = setOf("done", "fail")))
    }

    @Test
    fun whatWaitsStaysUnseenAfterLooking() {
        val inbox = AttentionInbox.of(listOf(session("q", Activity.Waiting, 1, WaitingFor.Question)), emptyList())
        assertTrue(inbox.unseen(seen = inbox.news))
    }
}

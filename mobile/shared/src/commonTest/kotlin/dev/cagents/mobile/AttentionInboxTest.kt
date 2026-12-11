package dev.cagents.mobile

import dev.cagents.mobile.client.Ask
import dev.cagents.mobile.client.AttentionInbox
import dev.cagents.mobile.protocol.Activity
import dev.cagents.mobile.protocol.Notice
import dev.cagents.mobile.protocol.NoticeKind
import dev.cagents.mobile.protocol.RequestKind
import dev.cagents.mobile.protocol.RequestSummary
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
        request: RequestSummary? = null,
    ) = Session(
        id = id,
        lineage = "L$id",
        activity = activity,
        activeAt = at,
        waitingFor = waitingFor,
        failure = failure,
        request = request,
    )

    @Test
    fun aCardSaysWhatTheRequestAsks() {
        val asks = RequestSummary(RequestKind.Question, "Which database should the tests use? (+1 more)")
        val runs = RequestSummary(RequestKind.Approval, "Bash: cargo test --workspace")
        val sessions = listOf(
            session("question", Activity.Waiting, 3, WaitingFor.Question, request = asks),
            session("approve", Activity.Waiting, 2, request = runs),
            session("terminal", Activity.Waiting, 1, WaitingFor.Approval),
        )
        val notices = listOf(
            Notice(
                id = "n1",
                kind = NoticeKind.Waiting,
                asks = true,
                title = "Agent needs your attention",
                session = "approve",
                preview = "An earlier question",
                request = RequestKind.Question,
            ),
        )
        val inbox = AttentionInbox.of(sessions, notices)
        val bySession = inbox.needsYou.associateBy { it.session?.id }
        assertEquals(asks.summary, bySession.getValue("question").detail)
        // The current request outranks what the notice said when it arrived.
        assertEquals(runs.summary, bySession.getValue("approve").detail)
        // and its heading says what that request is, so the two agree.
        assertEquals(Ask.Approval, bySession.getValue("approve").ask)
        // A terminal agent has no summary, and its card keeps the plain ask.
        assertEquals(null, bySession.getValue("terminal").detail)
        assertEquals(Ask.Approval, bySession.getValue("terminal").ask)
    }

    @Test
    fun aRequestNamesTheAskItsProviderLeftOut() {
        val consent = RequestSummary(RequestKind.Consent, "Sign in to GitHub")
        val inbox = AttentionInbox.of(listOf(session("mcp", Activity.Waiting, request = consent)), emptyList())
        assertEquals(Ask.Consent, inbox.needsYou.single().ask)
        assertEquals("Sign in to GitHub", inbox.needsYou.single().detail)
    }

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
        // A problem has no notice to acknowledge, but can be dismissed.
        assertTrue(inbox.failed[0].clearable)
        assertTrue(inbox.failed[0].notices.isEmpty())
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

    @Test
    fun aDismissedProblemLeavesUntilItsSessionReportsAnother() {
        val limited = session("limited", Activity.Idle, 1, failure = "Usage limit reached")
        val problem = AttentionInbox.of(listOf(limited), emptyList()).failed.single()
        assertEquals(Ask.Problem, problem.ask)
        val dismissed = setOf(problem.problem!!)

        assertTrue(AttentionInbox.of(listOf(limited), emptyList(), dismissed).isEmpty)
        // Another problem from the same session shows.
        val other = limited.copy(failure = "Authentication expired")
        assertEquals("Authentication expired", AttentionInbox.of(listOf(other), emptyList(), dismissed).failed.single().detail)
        // What prunes the dismissed set sees each problem reported, dismissed or not.
        assertEquals(dismissed, AttentionInbox.problems(listOf(limited, session("ok", Activity.Idle, 2))))
    }

    @Test
    fun clearingAFailureAlsoDismissesTheProblemItsSessionStillReports() {
        // A failed turn leaves its session reporting the failure after its
        // notice is acknowledged; the card must leave all the same.
        val broke = session("broke", Activity.Idle, 1, failure = "Tests failed")
        val failure = Notice(id = "f", kind = NoticeKind.Failed, title = "Agent failed", session = "broke")
        val outcome = AttentionInbox.of(listOf(broke), listOf(failure)).failed.single()
        assertEquals(listOf("f"), outcome.notices)
        val problem = outcome.problem!!

        // Acknowledged without it, the problem would take the card's place.
        assertEquals(Ask.Problem, AttentionInbox.of(listOf(broke), emptyList()).failed.single().ask)
        assertTrue(AttentionInbox.of(listOf(broke), emptyList(), setOf(problem)).isEmpty)
    }

    @Test
    fun aClearedFailureStaysClearedWhenItsTextArrivesLaterOrChanges() {
        // #6858: the notice can reach the phone before the session update
        // carrying the failure, and the person clears it in between.
        val fresh = session("broke", Activity.Idle, 1)
        val failure = Notice(id = "f", kind = NoticeKind.Failed, title = "Agent failed", session = "broke")
        val card = AttentionInbox.of(listOf(fresh), listOf(failure)).failed.single()
        assertTrue(card.clearable)
        var dismissed = setOf(card.problem!!)

        // Acknowledged; then the failure lands, and is later reworded.
        val failed = fresh.copy(failure = "Tests failed")
        dismissed = AttentionInbox.stillDismissed(dismissed, listOf(failed))
        assertTrue(AttentionInbox.of(listOf(failed), emptyList(), dismissed).isEmpty)
        val reworded = failed.copy(failure = "Tests failed: 3 of 120")
        dismissed = AttentionInbox.stillDismissed(dismissed, listOf(reworded))
        assertTrue(AttentionInbox.of(listOf(reworded), emptyList(), dismissed).isEmpty)

        // Once the session works again, a problem it reports after shows.
        dismissed = AttentionInbox.stillDismissed(dismissed, listOf(reworded.copy(activity = Activity.Working, failure = null)))
        assertTrue(dismissed.isEmpty())
        val again = reworded.copy(failure = "Usage limit reached")
        assertEquals(Ask.Problem, AttentionInbox.of(listOf(again), emptyList(), dismissed).failed.single().ask)
    }

    @Test
    fun aFailureCantBeClearedWhileItsSessionStillSaysItWorks() {
        // The quiet a cleared card leaves is forgotten when its session works
        // again. That can't be the run that failed: until the session stops
        // working, its failure isn't offered to clear at all.
        val working = session("broke", Activity.Working, 1)
        val failure = Notice(id = "f", kind = NoticeKind.Failed, title = "Agent failed", session = "broke")
        assertTrue(AttentionInbox.of(listOf(working), listOf(failure)).failed.isEmpty())
        assertTrue(AttentionInbox.of(listOf(working.copy(activity = Activity.Idle)), listOf(failure)).failed.single().clearable)
    }

    @Test
    fun aDismissalIsForgottenOnceItsSessionIsGoneOrNoLongerReportsIt() {
        val limited = session("limited", Activity.Idle, 1, failure = "Usage limit reached")
        val dismissed = setOf(AttentionInbox.problemKey(limited)!!, AttentionInbox.quietKey("gone"))
        assertEquals(setOf(AttentionInbox.problemKey(limited)!!), AttentionInbox.stillDismissed(dismissed, listOf(limited)))
        assertTrue(AttentionInbox.stillDismissed(dismissed, listOf(limited.copy(failure = null))).isEmpty())
    }

    private fun message(id: String, session: String, preview: String? = null) =
        Notice(id = id, kind = NoticeKind.MessageReceived, asks = true, title = "Session messages waiting", session = session, preview = preview)

    @Test
    fun aMessageDoesNotHideTheApprovalItsSessionWaitsOn() {
        val approval = RequestSummary(RequestKind.Approval, "Bash: rm -rf target")
        val waiting = session("s", Activity.Waiting, 1, request = approval)
        val notices = listOf(
            message("m2", "s", "Can you also run the linter?"),
            message("m1", "s", "Hold on"),
            Notice(id = "w", kind = NoticeKind.Waiting, asks = true, session = "s", request = RequestKind.Approval),
        )
        val card = AttentionInbox.of(listOf(waiting), notices).needsYou.single()

        assertEquals(Ask.Approval, card.ask)
        assertEquals(approval.summary, card.detail)
        // The messages add to the card, newest preview first, rather than
        // standing for it; clearing still covers all three notices.
        val aside = card.asides.single()
        assertEquals(Ask.Messages, aside.ask)
        assertEquals(listOf("m2", "m1"), aside.notices)
        assertEquals("Can you also run the linter?", aside.preview)
        assertEquals(listOf("m2", "m1", "w"), card.notices)
        assertFalse(card.clearable)
    }

    @Test
    fun aMessageAloneStillLetsTheRequestLead() {
        // The waiting notice was read on the computer; the request wasn't answered.
        val question = RequestSummary(RequestKind.Question, "Which branch?")
        val waiting = session("s", Activity.Waiting, 1, WaitingFor.Question, request = question)
        val card = AttentionInbox.of(listOf(waiting), listOf(message("m", "s"))).needsYou.single()
        assertEquals(Ask.Question, card.ask)
        assertEquals("Which branch?", card.detail)
        assertEquals(null, card.asides.single().preview)
    }

    @Test
    fun aTerminalAgentsRequestLeadsWithWhatItsNoticeSaid() {
        // A terminal agent sends no summary: its waiting notice says what it asks.
        val terminal = session("t", Activity.Waiting, 1, WaitingFor.Approval)
        val notices = listOf(
            message("m", "t", "ping"),
            Notice(id = "w", kind = NoticeKind.Waiting, asks = true, session = "t", preview = "Allow npm install?", request = RequestKind.Approval),
        )
        val card = AttentionInbox.of(listOf(terminal), notices).needsYou.single()
        assertEquals(Ask.Approval, card.ask)
        assertEquals("Allow npm install?", card.detail)
        assertEquals(listOf("m"), card.asides.single().notices)
    }

    @Test
    fun aWaitingSessionLeadsItsCardEvenWhenItsProviderDoesntSayWhatFor() {
        // A terminal agent at a prompt its provider doesn't name, then a message.
        val waiting = session("s", Activity.Waiting, 1)
        val card = AttentionInbox.of(listOf(waiting), listOf(message("m", "s", "Looks good?"))).needsYou.single()
        assertEquals(Ask.Reply, card.ask)
        assertEquals(null, card.detail)
        assertEquals("Looks good?", card.asides.single().preview)
        // A message to a session that no longer waits is the card itself.
        val moved = AttentionInbox.of(listOf(session("s", Activity.Idle, 1)), listOf(message("m", "s", "Looks good?")))
        assertEquals(Ask.Messages, moved.needsYou.single().ask)
        assertEquals("Looks good?", moved.needsYou.single().detail)
        assertTrue(moved.needsYou.single().asides.isEmpty())
    }
}

package dev.cagents.mobile

import dev.cagents.mobile.client.AttentionInbox
import dev.cagents.mobile.client.RowMark
import dev.cagents.mobile.client.RowState
import dev.cagents.mobile.client.SessionEntry
import dev.cagents.mobile.protocol.Activity
import dev.cagents.mobile.protocol.AgentStanding
import dev.cagents.mobile.protocol.RequestKind
import dev.cagents.mobile.protocol.RequestSummary
import dev.cagents.mobile.protocol.Session
import dev.cagents.mobile.protocol.SessionLimit
import dev.cagents.mobile.protocol.WaitingFor
import kotlin.test.Test
import kotlin.test.assertEquals
import kotlin.test.assertFalse
import kotlin.test.assertNull
import kotlin.test.assertTrue

class RowMarkTest {
    private fun session(
        id: String,
        activity: Activity = Activity.Idle,
        waitingFor: WaitingFor? = null,
        failure: String? = null,
        exited: Boolean = false,
        provider: String? = "claude",
    ) = Session(id = id, activity = activity, waitingFor = waitingFor, failure = failure, exited = exited, provider = provider)

    private fun mark(vararg sessions: Session) = RowMark.of(sessions.map { SessionEntry(it) })

    @Test
    fun anEmptyRowHasNoMark() {
        assertEquals(RowMark.None, RowMark.of(emptyList()))
        assertFalse(RowMark.None.needsYou)
    }

    @Test
    fun aPermissionOutranksAPlanAQuestionAWaitAFailureAndWork() {
        val working = session("working", Activity.Working)
        val failed = session("failed", failure = "Usage limit reached")
        val waits = session("waits", Activity.Waiting)
        val question = session("question", Activity.Waiting, WaitingFor.Question)
        val plan = session("plan", Activity.Waiting, WaitingFor.Plan)
        val approval = session("approval", Activity.Waiting, WaitingFor.Approval)
        assertEquals(RowState.Working, mark(working).state)
        assertEquals(RowState.Failed to "failed", mark(working, failed).let { it.state to it.about?.id })
        assertEquals(RowState.Waiting to "waits", mark(working, failed, waits).let { it.state to it.about?.id })
        assertEquals(RowState.Question, mark(working, failed, waits, question).state)
        assertEquals(RowState.Plan, mark(question, plan, waits).state)
        assertEquals(RowState.Approval to "approval", mark(working, question, approval, plan).let { it.state to it.about?.id })
        assertTrue(mark(failed).needsYou)
        assertFalse(mark(working).needsYou)
    }

    @Test
    fun aChatOutOfUsageWaitsForItRatherThanFailed() {
        val limited = session("limited", failure = "Usage limit reached").copy(limit = SessionLimit(1_000))
        assertEquals(RowState.Limited to "limited", mark(session("working", Activity.Working), limited).let { it.state to it.about?.id })
        assertFalse(mark(limited).needsYou)
        assertEquals(RowState.Failed, mark(limited, session("failed", failure = "Exited with 1")).state)
        assertEquals(RowState.Working, mark(limited.copy(activity = Activity.Working)).state)
        // It has nothing left to go on with.
        assertEquals(RowState.Failed, mark(limited.copy(exited = true)).state)
        assertNull(RowMark.of(listOf(SessionEntry(limited)), setOf(AttentionInbox.quietKey("limited"))).state)
    }

    @Test
    fun aLimitOutranksTheSubagentsThatGoOn() {
        val limited = session("limited", Activity.Working, failure = "Usage limit reached").copy(standing = AgentStanding.Limited)
        assertEquals(RowState.Limited, mark(limited).state)
        // Cleared in Attention, it isn't at work either.
        assertNull(RowMark.of(listOf(SessionEntry(limited)), setOf(AttentionInbox.quietKey("limited"))).state)
        // What it asks comes first.
        assertEquals(RowState.Approval, mark(limited.copy(activity = Activity.Waiting, waitingFor = WaitingFor.Approval)).state)
    }

    @Test
    fun anAutoResumingLimitIsQuietUsageWaitBelowWorking() {
        val waiting = session("wait", Activity.Idle, failure = "Usage limit reached").copy(
            standing = AgentStanding.Limited,
            limit = SessionLimit(1_000, goesOn = true),
        )
        val stuck = session("stuck", Activity.Idle, failure = "Usage limit reached").copy(
            standing = AgentStanding.Limited,
            limit = SessionLimit(1_000, goesOn = false),
        )
        val working = session("working", Activity.Working)
        val background = session("bg", Activity.Working).copy(standing = AgentStanding.Background)
        assertEquals(RowState.UsageWait, mark(waiting).state)
        assertFalse(mark(waiting).needsYou)
        // Quiet usage waits rank below active work, above background, and below stuck limits.
        assertEquals(RowState.Working to "working", mark(waiting, working).let { it.state to it.about?.id })
        assertEquals(RowState.UsageWait to "wait", mark(waiting, background).let { it.state to it.about?.id })
        assertEquals(RowState.Limited to "stuck", mark(waiting, stuck).let { it.state to it.about?.id })
        // Subagents still working on an auto-resuming chat keep UsageWait rather than flashing yellow.
        assertEquals(RowState.UsageWait, mark(waiting.copy(activity = Activity.Working)).state)
    }

    @Test
    fun whatGoesOnWithoutTheAgentIsNotWork() {
        val waits = session("waits", Activity.Working).copy(standing = AgentStanding.Background, background = "Running cargo test")
        val server = session("server").copy(standing = AgentStanding.LeftRunning)
        val later = session("later").copy(standing = AgentStanding.Scheduled, background = "Runs again at 18:00")
        assertEquals(RowState.Background, mark(waits).state)
        assertEquals(RowState.Background, mark(server).state)
        assertNull(mark(later).state)
        assertFalse(mark(waits).needsYou)
        assertEquals(RowState.Working to "working", mark(waits, session("working", Activity.Working)).let { it.state to it.about?.id })
        // An older computer says it only by the sentence.
        assertEquals(RowState.Background, mark(waits.copy(standing = null)).state)
        assertNull(mark(later.copy(standing = null)).state)
        assertEquals(RowState.Working, mark(waits.copy(standing = AgentStanding.Stopping, background = null)).state)
    }

    @Test
    fun aRunThatWentWrongIsMarkedWithoutItsReason() {
        for (standing in listOf(AgentStanding.Failed, AgentStanding.Crashed, AgentStanding.CutOff)) {
            assertEquals(RowState.Failed, mark(session("s").copy(standing = standing)).state)
        }
        assertNull(mark(session("s", Activity.Unknown).copy(standing = AgentStanding.NotConnected)).state)
    }

    @Test
    fun aRequestSaysWhatItWaitsForWhenTheProviderDoesNot() {
        val consent = session("c", Activity.Waiting).copy(request = RequestSummary(kind = RequestKind.Consent, summary = "Share the screen"))
        assertEquals(RowState.Approval, mark(consent).state)
    }

    @Test
    fun anExitedSessionMarksOnlyItsFailure() {
        assertNull(mark(session("gone", Activity.Waiting, WaitingFor.Approval, exited = true)).state)
        assertEquals(RowState.Failed, mark(session("crashed", failure = "Exited with 1", exited = true)).state)
        // A problem reported while it works or waits gives way to that.
        assertEquals(RowState.Working, mark(session("busy", Activity.Working, failure = "Retrying")).state)
    }

    @Test
    fun theLeadIsTheFirstLiveAgentWhateverItsStateThenAPlainTerminal() {
        val shell = session("shell", Activity.Working, provider = null)
        val idle = session("idle")
        val waits = session("waits", Activity.Waiting)
        val works = session("works", Activity.Working)
        val gone = session("gone", Activity.Working, exited = true)
        assertEquals("idle", mark(shell, gone, idle, waits, works).lead?.id)
        assertEquals("waits", mark(shell, waits, idle).lead?.id)
        assertEquals("shell", mark(shell, gone).lead?.id)
        assertNull(mark(gone).lead)
        assertEquals(4, mark(shell, idle, waits, works, gone).live)
    }

    @Test
    fun countsTheAgentsASessionStarted() {
        val lead = session("lead")
        val helper = session("helper", Activity.Waiting, WaitingFor.Question)
        val mark = RowMark.of(listOf(SessionEntry(lead, listOf(helper))))
        assertEquals(2, mark.live)
        assertEquals(RowState.Question to "helper", mark.state to mark.about?.id)
    }

    @Test
    fun aProblemClearedInAttentionIsNoLongerMarked() {
        val failed = session("failed", failure = "Usage limit reached")
        val cleared = setOf(AttentionInbox.problemKey(failed)!!)
        assertNull(RowMark.of(listOf(SessionEntry(failed)), cleared).state)
        assertNull(RowMark.of(listOf(SessionEntry(failed)), setOf(AttentionInbox.quietKey("failed"))).state)
        // Another problem from it shows.
        assertEquals(RowState.Failed, RowMark.of(listOf(SessionEntry(failed.copy(failure = "Exited with 1"))), cleared).state)
    }
}

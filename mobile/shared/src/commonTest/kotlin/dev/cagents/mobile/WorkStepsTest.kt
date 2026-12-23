package dev.cagents.mobile

import dev.cagents.mobile.client.ConnectionLost
import dev.cagents.mobile.client.RowState
import dev.cagents.mobile.client.StepProblem
import dev.cagents.mobile.client.WaitsOn
import dev.cagents.mobile.client.WorkStep
import dev.cagents.mobile.client.WorkSteps
import dev.cagents.mobile.client.steps
import dev.cagents.mobile.client.takeStep
import dev.cagents.mobile.client.waitsOn
import dev.cagents.mobile.protocol.BranchPush
import dev.cagents.mobile.protocol.Call
import dev.cagents.mobile.protocol.CheckCounts
import dev.cagents.mobile.protocol.CommitOffer
import dev.cagents.mobile.protocol.PullRequestState
import dev.cagents.mobile.protocol.ReviewState
import dev.cagents.mobile.protocol.SentBack
import dev.cagents.mobile.protocol.WorkDone
import dev.cagents.mobile.protocol.WorkItem
import dev.cagents.mobile.protocol.WorkNext
import dev.cagents.mobile.protocol.WorkPullRequest
import kotlinx.coroutines.test.runTest
import kotlin.test.Test
import kotlin.test.assertEquals
import kotlin.test.assertNull

class WorkStepsTest {
    private val commit = WorkNext(commit = CommitOffer("one"))
    private val push = WorkNext(push = BranchPush("two"))
    private val call = Call.CommitWork("i", "one", "Say it")
    private fun problem(text: String) = StepProblem(WorkStep.Commit, text)
    private val shown = mutableListOf<WorkSteps>()

    private suspend fun take(take: suspend () -> WorkDone, next: suspend () -> WorkNext) =
        takeStep(WorkStep.Commit, call, WorkSteps(commit, problem = problem("before")), { assertEquals(call, it); take() }, next, { problem(it.message.orEmpty()) }) { shown += it }

    @Test
    fun aStepTakenLeadsToTheNext() = runTest {
        assertEquals("Committed.", take({ WorkDone("Committed.") }, { push })?.text)
        assertEquals(listOf(WorkSteps(commit, taking = WorkStep.Commit), WorkSteps(push)), shown)
        assertEquals(listOf(WorkStep.Push), push.steps)
    }

    @Test
    fun aRefusedStepShowsTheWorkAsItIsNow() = runTest {
        val now = WorkNext(commit = CommitOffer("three"))
        assertNull(take({ throw IllegalStateException("It changed.") }, { now }))
        assertEquals(WorkSteps(now, problem = problem("It changed.")), shown.last())
    }

    @Test
    fun aLostAnswerOffersNothingUntilTheComputerIsBack() = runTest {
        val lost: suspend () -> Nothing = { throw ConnectionLost("Lost.") }
        assertNull(take(lost, lost))
        assertEquals(WorkSteps(next = null, problem = problem("Lost.")), shown.last())
    }

    private val open = WorkPullRequest(12, state = PullRequestState.Open)
    private fun waits(pullRequest: WorkPullRequest, sentBack: SentBack? = null, agent: RowState? = null) =
        waitsOn(WorkItem("i", pullRequest = pullRequest, sentBack = sentBack), agent)

    @Test
    fun aPullRequestWithNothingLeftWaitsForThePerson() {
        assertEquals(WaitsOn.You, waits(open))
        assertEquals(WaitsOn.You, waits(open.copy(review = ReviewState.Approved, checks = CheckCounts(passed = 3, skipped = 1))))
        assertEquals(WaitsOn.Others, waits(open.copy(review = ReviewState.Required)))
        assertEquals(WaitsOn.Others, waits(open.copy(checks = CheckCounts(passed = 3, pending = 1))))
        assertEquals(WaitsOn.Others, waits(open.copy(draft = true)))
    }

    @Test
    fun problemsNobodyHasWaitForThePerson() {
        val failing = open.copy(checks = CheckCounts(passed = 2, failed = 1, pending = 1))
        assertEquals(WaitsOn.You, waits(failing))
        assertEquals(WaitsOn.You, waits(open.copy(conflicts = true)))
        assertEquals(WaitsOn.You, waits(open.copy(review = ReviewState.ChangesRequested)))
        assertEquals(WaitsOn.Agent, waits(failing, agent = RowState.Working), "its agent is at work on it")
        assertEquals(WaitsOn.Others, waits(failing.copy(draft = true)), "a draft isn't finished")
    }

    @Test
    fun problemsWaitForWhoeverHasThem() {
        val failing = open.copy(checks = CheckCounts(failed = 1))
        assertEquals(WaitsOn.Agent, waits(failing, SentBack("Sent back to its agent")))
        assertEquals(WaitsOn.You, waits(failing, SentBack("Needs you: its agent is closed", needsYou = true)))
        assertEquals(WaitsOn.Agent, waits(failing, SentBack("Needs you", needsYou = true), RowState.Working), "an agent took it up again")
        assertEquals(WaitsOn.You, waits(failing, SentBack("Sent back to its agent"), RowState.Approval), "the agent asks the person")
    }
}

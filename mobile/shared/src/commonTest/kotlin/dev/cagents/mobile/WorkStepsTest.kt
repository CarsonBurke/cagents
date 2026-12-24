package dev.cagents.mobile

import dev.cagents.mobile.client.ConnectionLost
import dev.cagents.mobile.client.StepProblem
import dev.cagents.mobile.client.WorkStep
import dev.cagents.mobile.client.WorkSteps
import dev.cagents.mobile.client.byNextStep
import dev.cagents.mobile.client.steps
import dev.cagents.mobile.client.takeStep
import dev.cagents.mobile.protocol.BranchPush
import dev.cagents.mobile.protocol.Call
import dev.cagents.mobile.protocol.CommitOffer
import dev.cagents.mobile.protocol.NextStep
import dev.cagents.mobile.protocol.NextStepGroup
import dev.cagents.mobile.protocol.WorkDone
import dev.cagents.mobile.protocol.WorkItem
import dev.cagents.mobile.protocol.WorkNext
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

    @Test
    fun workIsShownByWhatComesNextAndWhatTheComputerDoesNotSayLast() {
        fun item(id: String, group: NextStepGroup?) = WorkItem(id, nextStep = group?.let { NextStep(it) })
        val grouped = byNextStep(
            listOf(
                item("draft", null),
                item("going", NextStepGroup.UnderWay),
                item("ready", NextStepGroup.ReadyToMerge),
                item("later word", NextStepGroup.Unknown),
                item("asks", NextStepGroup.NeedsYou),
                item("fails", NextStepGroup.NeedsYou),
            ),
            { it },
        )
        assertEquals(
            listOf(
                NextStepGroup.NeedsYou to listOf("asks", "fails"),
                NextStepGroup.ReadyToMerge to listOf("ready"),
                NextStepGroup.UnderWay to listOf("going"),
                NextStepGroup.Unknown to listOf("draft", "later word"),
            ),
            grouped.map { (group, items) -> group to items.map { it.id } },
        )
    }
}

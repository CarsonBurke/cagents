package dev.cagents.mobile.android.ui

import dev.cagents.mobile.protocol.Check
import dev.cagents.mobile.protocol.CheckCounts
import dev.cagents.mobile.protocol.CheckState
import dev.cagents.mobile.protocol.NextStep
import dev.cagents.mobile.protocol.NextStepGroup
import dev.cagents.mobile.protocol.PullRequestState
import dev.cagents.mobile.protocol.ReviewState
import dev.cagents.mobile.protocol.SentBack
import dev.cagents.mobile.protocol.WorkItem
import dev.cagents.mobile.protocol.WorkPullRequest
import dev.cagents.mobile.protocol.WorkSize
import kotlin.test.Test
import kotlin.test.assertEquals
import kotlin.test.assertFalse
import kotlin.test.assertNull
import kotlin.test.assertTrue

class WorkFactsTest {
    private val open = WorkPullRequest(12, state = PullRequestState.Open)
    private fun facts(item: WorkItem, project: String? = null) = workFacts(item, project).map { it.text }

    @Test
    fun whatIsWrongComesFirst() {
        val item = WorkItem(
            "i",
            pullRequest = open.copy(conflicts = true, review = ReviewState.ChangesRequested, checks = CheckCounts(passed = 3, failed = 1, pending = 2)),
            size = WorkSize(14, 3, 1),
            uncommitted = 2,
            unpushed = true,
        )
        assertEquals(
            listOf("Conflicts", "1 check failed", "Changes requested", "shop", "+14 −3", "1 file", "2 not committed", "Not all pushed"),
            facts(item, "shop"),
        )
    }

    @Test
    fun checksSayWhereTheyStand() {
        fun checks(counts: CheckCounts) = facts(WorkItem("i", pullRequest = open.copy(checks = counts)))
        assertEquals(listOf("2 checks running"), checks(CheckCounts(passed = 3, pending = 2)))
        assertEquals(listOf("Checks passed"), checks(CheckCounts(passed = 3, skipped = 1)))
        assertEquals(listOf("1 check cancelled"), checks(CheckCounts(passed = 3, cancelled = 1)), "those that passed don't make up for it")
    }

    @Test
    fun whatCanBeMergedSaysWhatItLacks() {
        fun ready(pullRequest: WorkPullRequest) = facts(WorkItem("i", pullRequest = pullRequest, nextStep = NextStep(NextStepGroup.ReadyToMerge)))
        assertEquals(listOf("Not reviewed", "No checks"), ready(open))
        assertEquals(listOf("Not reviewed", "Checks skipped"), ready(open.copy(checks = CheckCounts(skipped = 1))))
        assertEquals(listOf("Checks passed", "Approved"), ready(open.copy(review = ReviewState.Approved, checks = CheckCounts(passed = 3))))
    }

    @Test
    fun aRowSaysWhyItsWorkStandsWhereItDoes() {
        val old = WorkItem("i", sentBack = SentBack("Needs you: `test` still fails", needsYou = true))
        assertEquals("Needs you: test still fails", old.stepText(), "an older computer says only this")
        assertTrue(old.stepNeedsYou)
        val going = old.copy(nextStep = NextStep(NextStepGroup.UnderWay, "An agent works on it"))
        assertEquals("An agent works on it", going.stepText(), "it was taken up again")
        assertFalse(going.stepNeedsYou)
        assertNull(old.copy(nextStep = NextStep(NextStepGroup.NeedsYou)).stepText(), "its facts say why")
    }

    @Test
    fun aMergedOneNeedsNothingMore() {
        assertEquals(listOf("Merged"), facts(WorkItem("i", pullRequest = open.copy(state = PullRequestState.Merged, conflicts = true))))
    }

    @Test
    fun aBranchNotMeasuredSaysNothingOfItsSize() {
        assertEquals(emptyList(), facts(WorkItem("i", branch = "b")))
        assertEquals(listOf("1 file"), facts(WorkItem("i", branch = "b", size = WorkSize(0, 0, 1))), "a mode or a picture changes no line")
    }

    @Test
    fun checksAreSummedUpFailedFirst() {
        val checks = listOf(CheckState.Passed, CheckState.Failed, CheckState.Passed, CheckState.Pending).map { Check("c", state = it) }
        assertEquals("1 failed, 1 running, 2 passed", checksSummary(checks))
    }
}

package dev.cagents.mobile.android.ui

import dev.cagents.mobile.protocol.Check
import dev.cagents.mobile.protocol.CheckCounts
import dev.cagents.mobile.protocol.CheckState
import dev.cagents.mobile.protocol.PullRequestState
import dev.cagents.mobile.protocol.ReviewState
import dev.cagents.mobile.protocol.WorkItem
import dev.cagents.mobile.protocol.WorkPullRequest
import dev.cagents.mobile.protocol.WorkSize
import kotlin.test.Test
import kotlin.test.assertEquals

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
        assertEquals(listOf("Ready to merge"), checks(CheckCounts(skipped = 1)), "one skipped neither passed nor holds it up")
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

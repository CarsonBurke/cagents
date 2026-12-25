package dev.cagents.mobile.android.ui

import dev.cagents.mobile.client.RowState
import dev.cagents.mobile.client.WorkFile
import dev.cagents.mobile.client.WorkStep
import dev.cagents.mobile.protocol.BranchPush
import dev.cagents.mobile.protocol.Check
import dev.cagents.mobile.protocol.CheckCounts
import dev.cagents.mobile.protocol.CheckState
import dev.cagents.mobile.protocol.FileChange
import dev.cagents.mobile.protocol.NextStep
import dev.cagents.mobile.protocol.NextStepGroup
import dev.cagents.mobile.protocol.PullRequestState
import dev.cagents.mobile.protocol.ReviewState
import dev.cagents.mobile.protocol.SentBack
import dev.cagents.mobile.protocol.WorkCommit
import dev.cagents.mobile.protocol.WorkItem
import dev.cagents.mobile.protocol.WorkNext
import dev.cagents.mobile.protocol.WorkPullRequest
import kotlin.test.Test
import kotlin.test.assertEquals
import kotlin.test.assertFalse
import kotlin.test.assertNull
import kotlin.test.assertTrue

class WorkFactsTest {
    private val open = WorkPullRequest(12, state = PullRequestState.Open)
    private fun held(item: WorkItem, state: RowState? = null) = heldUp(item, state)?.text

    @Test
    fun aRowSaysWhatHoldsItsWorkUpAndOnlyThen() {
        val item = WorkItem("i", pullRequest = open.copy(checks = CheckCounts(passed = 3)))
        assertNull(held(item))
        val wrong = item.copy(pullRequest = open.copy(conflicts = true, review = ReviewState.ChangesRequested, checks = CheckCounts(failed = 2)), unpushed = true, uncommitted = 2)
        assertEquals("Waiting for your permission.", held(wrong, RowState.Approval), "nothing else moves until it is answered")
        assertEquals("Has merge conflicts.", held(wrong))
        assertEquals("2 checks fail.", held(wrong.copy(pullRequest = wrong.pullRequest?.copy(conflicts = false))))
        assertEquals("1 check fails.", held(item.copy(pullRequest = open.copy(checks = CheckCounts(failed = 1)))))
        assertEquals("A reviewer asked for changes.", held(item.copy(pullRequest = open.copy(review = ReviewState.ChangesRequested))))
        assertEquals("Has commits that aren’t pushed.", held(item.copy(unpushed = true, uncommitted = 2)))
        assertEquals("1 check was cancelled.", held(item.copy(pullRequest = open.copy(checks = CheckCounts(passed = 3, cancelled = 1)))))
        assertEquals("Has changes that aren’t committed.", held(WorkItem("i", branch = "b", uncommitted = 1)))
    }

    @Test
    fun onlyWhatCanBeMergedIsMarkedReady() {
        val passed = WorkItem("i", pullRequest = open.copy(checks = CheckCounts(passed = 3)))
        assertFalse(readyToMerge(passed, null), "it may still wait for a review")
        val ready = passed.copy(nextStep = NextStep(NextStepGroup.ReadyToMerge))
        assertTrue(readyToMerge(ready, null))
        assertFalse(readyToMerge(ready, heldUp(ready, RowState.Approval)))
    }

    @Test
    fun whatAnAgentIsPuttingRightIsNotHeldUp() {
        val failing = WorkItem("i", pullRequest = open.copy(checks = CheckCounts(failed = 1)))
        assertNull(held(failing, RowState.Working))
        assertNull(held(failing.copy(nextStep = NextStep(NextStepGroup.UnderWay, "An agent works on it"))))
        assertEquals("Its agent is out of usage.", held(failing, RowState.Limited))
    }

    @Test
    fun whatTheComputerSaysOfItComesBeforeTheUsualWords() {
        val unpushed = WorkItem("i", pullRequest = open, unpushed = true, nextStep = NextStep(NextStepGroup.NeedsYou, "Has 2 commits that aren't pushed"))
        assertEquals("Has 2 commits that aren't pushed.", held(unpushed))
        val merged = unpushed.copy(pullRequest = open.copy(state = PullRequestState.Merged, conflicts = true))
        assertNull(held(merged), "it needs nothing more")
    }

    @Test
    fun aPageSaysWhereChecksStandAndWhatAReadyOneLacks() {
        fun checks(counts: CheckCounts) = checkFacts(open.copy(checks = counts), ready = false)
        assertEquals(listOf("2 checks running"), checks(CheckCounts(passed = 3, pending = 2)))
        assertEquals(listOf("checks passed"), checks(CheckCounts(passed = 3, skipped = 1)))
        assertEquals(listOf("1 check cancelled"), checks(CheckCounts(passed = 3, cancelled = 1)), "those that passed don't make up for it")
        assertEquals(emptyList(), checks(CheckCounts(passed = 3, failed = 1)), "those that failed are named beneath")
        assertEquals(listOf("not reviewed", "no checks"), checkFacts(open, ready = true))
        assertEquals(listOf("not reviewed", "checks skipped"), checkFacts(open.copy(checks = CheckCounts(skipped = 1)), ready = true))
        assertEquals(listOf("checks passed"), checkFacts(open.copy(review = ReviewState.Approved, checks = CheckCounts(passed = 3)), ready = true))
        assertEquals(emptyList(), checkFacts(open.copy(state = PullRequestState.Merged), ready = true))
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
    fun checksAreSummedUpFailedFirst() {
        val checks = listOf(CheckState.Passed, CheckState.Failed, CheckState.Passed, CheckState.Pending).map { Check("c", state = it) }
        assertEquals("1 failed, 1 running, 2 passed", checksSummary(checks))
    }

    @Test
    fun aHeadingCountsTheFilesTooManyToList() {
        val files = listOf(WorkFile(FileChange("a", addedLines = 14, removedLines = 3), null))
        assertEquals("1 · +14 −3", filesSummary(files, 1))
        // The lines would be those of the listed files alone.
        assertEquals("1203", filesSummary(files, 1203))
        assertEquals("1+", filesSummary(files, null))
    }

    @Test
    fun aPushSaysWhatGoesBesideTheCommitsListed() {
        val offer = BranchPush("1f0c", commits = listOf(WorkCommit("b")), remote = "fork")
        fun said(offer: BranchPush) = unlistedCommits(offer) to stepLabel(WorkStep.Push, WorkNext(push = offer))
        assertEquals(null to "Push 1 commit", said(offer))
        assertEquals("12 earlier commits fork doesn’t have go with it." to "Push 13 commits", said(offer.copy(moreCommits = true, earlierCommits = 12)))
        assertEquals("1 earlier commit fork doesn’t have goes with it." to "Push 2 commits", said(offer.copy(moreCommits = true, earlierCommits = 1)))
        assertEquals("Any earlier commits fork doesn’t have go with it too." to "Push", said(offer.copy(moreCommits = true)))
    }
}

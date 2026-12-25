package dev.cagents.mobile.android.ui

import dev.cagents.mobile.client.AgentsTree
import dev.cagents.mobile.client.HistoryQuery
import dev.cagents.mobile.client.HistoryResults
import dev.cagents.mobile.client.HistorySearch
import dev.cagents.mobile.client.RowState
import dev.cagents.mobile.protocol.Project
import dev.cagents.mobile.protocol.SavedConversation
import dev.cagents.mobile.protocol.SavedConversations
import dev.cagents.mobile.protocol.Session
import dev.cagents.mobile.protocol.Work
import dev.cagents.mobile.protocol.WorkItem
import dev.cagents.mobile.protocol.WorkProject
import dev.cagents.mobile.protocol.WorkPullRequest
import kotlinx.coroutines.CoroutineScope
import kotlinx.coroutines.Dispatchers
import kotlin.test.Test
import kotlin.test.assertEquals
import kotlin.test.assertFalse
import kotlin.test.assertNull
import kotlin.test.assertTrue

/** What several computers have, as one list. */
class NetworkTest {
    @Test
    fun onlyAProjectOnTwoComputersNeedsItsComputerNamed() {
        assertEquals(setOf("cagents"), repeatedProjects(listOf(listOf("cagents", "notes", "notes"), listOf("Cagents ", "site"))))
        assertEquals(emptySet(), repeatedProjects(listOf(listOf("cagents", ""), listOf("site", ""))))
    }

    @Test
    fun theSameProjectOfTwoComputersIsFoundTogether() {
        val all = listOf("cagents@a", "notes@a", "Cagents@b", "site@b")
        assertEquals(listOf("cagents@a", "Cagents@b", "notes@a", "site@b"), besideNamesakes(all) { it.substringBefore('@') })
    }

    private fun saved(id: String, at: Long) = SavedConversation(id = id, provider = "claude", providerLabel = "Claude Code", title = id, updatedAt = at)

    @Test
    fun savedChatsOfEveryComputerAreNewestFirst() {
        val merged = SavedChats.of(
            listOf(
                "desk" to HistoryResults(conversations = listOf(saved("a", 9), saved("b", 3))),
                "laptop" to HistoryResults(conversations = listOf(saved("c", 5), saved("d", 1))),
            ),
        )
        assertEquals(listOf("a", "c", "b", "d"), merged.chats.map { it.chat.id })
        assertNull(merged.waitsFor)
    }

    @Test
    fun savedChatsStopWhereAComputersNextPageMayBeNewer() {
        val desk = HistoryResults(conversations = listOf(saved("a", 9)), more = true)
        val laptop = HistoryResults(conversations = listOf(saved("b", 5)))
        val waiting = SavedChats.of(listOf("desk" to desk, "laptop" to laptop))
        assertEquals(listOf("a"), waiting.chats.map { it.chat.id })
        assertEquals("desk", waiting.waitsFor)
        // One that can't be read holds up no other.
        val failed = SavedChats.of(listOf("desk" to desk.copy(failure = IllegalStateException("It can’t be reached.")), "laptop" to laptop))
        assertEquals(listOf("a", "b"), failed.chats.map { it.chat.id })
        assertNull(failed.waitsFor)
    }

    /** A computer that keeps [chats] and lists two at a time, beside a laptop with [others]. */
    private class Desk(var chats: List<SavedConversation>, private val others: List<SavedConversation>) {
        var reachable = true
        private val search = HistorySearch(CoroutineScope(Dispatchers.Unconfined)) { request ->
            check(reachable) { "It can’t be reached." }
            SavedConversations(chats.drop(request.from).take(2), more = request.from + 2 < chats.size)
        }

        fun ask() = search.ask(HistoryQuery(), again = true)
        fun more() = search.more()
        private fun merged() = SavedChats.of(listOf("desk" to search.results.value, "laptop" to HistoryResults(conversations = others)))
        val listed get() = merged().chats.map { it.chat.id }
        val waitsFor get() = merged().waitsFor
    }

    @Test
    fun savedChatsReadToTheirEndStayWhenAComputerIsAskedAgain() {
        val desk = Desk(listOf(saved("a", 9), saved("b", 7), saved("c", 5)), others = listOf(saved("x", 6), saved("y", 1)))
        desk.ask()
        assertEquals(listOf("a", "b"), desk.listed)
        desk.more()
        val all = listOf("a", "b", "x", "c", "y")
        assertEquals(all, desk.listed)
        assertNull(desk.waitsFor)

        repeat(2) {
            desk.ask()
            assertEquals(all, desk.listed)
            assertEquals("desk", desk.waitsFor)
        }
        desk.more()
        assertEquals(all, desk.listed)
        assertNull(desk.waitsFor)
    }

    @Test
    fun savedChatsReadPartOfTheWayStayWhenAComputerIsAskedAgain() {
        val old = listOf(saved("a", 90), saved("b", 70), saved("c", 60), saved("d", 40), saved("e", 10))
        val desk = Desk(old, others = listOf(saved("x", 50), saved("y", 5)))
        desk.ask()
        // A new one takes the last one's place on the first page.
        desk.chats = listOf(saved("new", 91)) + old
        desk.ask()
        assertEquals(listOf("new", "a", "b"), desk.listed)
        desk.chats = old
        desk.ask()
        desk.more()
        assertEquals(listOf("a", "b", "c", "x", "d"), desk.listed.filter { it != "new" })

        // The last one listed is gone on with, and is the newest now.
        desk.chats = listOf(saved("d", 95)) + old.filter { it.id != "d" }
        repeat(2) {
            desk.ask()
            assertEquals(listOf("d", "a", "b", "c", "x"), desk.listed.filter { it != "new" })
            assertEquals("desk", desk.waitsFor)
        }
    }

    @Test
    fun savedChatsListedPastAComputerThatFailedStayWhenItIsAskedAgain() {
        val desk = Desk(listOf(saved("a", 9), saved("b", 7), saved("c", 5)), others = listOf(saved("x", 6), saved("y", 1)))
        desk.ask()
        desk.reachable = false
        desk.more()
        assertEquals(listOf("a", "b", "x", "y"), desk.listed)
        desk.reachable = true
        desk.ask()
        assertEquals(listOf("a", "b", "x", "y"), desk.listed)
        assertEquals("desk", desk.waitsFor)
    }

    private fun work(vararg items: WorkItem, problem: String? = null) =
        Work(projects = listOf(WorkProject(id = "p", name = "cagents", problem = problem)), items = items.toList())

    private fun request(url: String) = WorkPullRequest(number = 7, url = url)

    @Test
    fun aPullRequestTwoComputersKnowIsListedOnceWhereItsWorkIs() {
        val url = "https://example.com/pull/7"
        val merged = MergedWork.of(
            listOf(
                ListedWork("desk", "desk", work(WorkItem(id = "x", project = "p", pullRequest = request(url), touchedAt = 5))),
                ListedWork(
                    "laptop", "laptop",
                    work(
                        WorkItem(id = "y", project = "p", pullRequest = request(url), branch = "seven", sessions = listOf("s"), touchedAt = 4),
                        WorkItem(id = "z", project = "p", branch = "later", touchedAt = 8),
                    ),
                    states = mapOf("s" to RowState.Working),
                ),
            ),
        )
        assertEquals(listOf("laptop/z", "laptop/y"), merged.items.map { it.key })
        assertEquals(RowState.Working, merged.items.last().state)
    }

    @Test
    fun anAgentWaitingOnAPullRequestShowsWhicheverComputerItIsOn() {
        val item = WorkItem(id = "x", project = "p", pullRequest = request("https://example.com/pull/7"), branch = "seven", sessions = listOf("s"))
        val merged = MergedWork.of(
            listOf(
                ListedWork("desk", "desk", work(item), states = mapOf("s" to RowState.Working)),
                ListedWork("laptop", "laptop", work(item), states = mapOf("s" to RowState.Approval)),
            ),
        )
        assertEquals(listOf(RowState.Approval), merged.items.map { it.state })
    }

    @Test
    fun nothingListedIsNothingInProgressOnlyOnceEveryComputerHasAnswered() {
        val waiting = MergedWork.of(listOf(ListedWork("desk", "desk", work()), ListedWork("laptop", "laptop", work = null)))
        assertEquals(listOf("laptop"), waiting.reading)
        assertFalse(waiting.complete)
        val away = MergedWork.of(listOf(ListedWork("desk", "desk", work = null, live = false)))
        assertEquals(emptyList(), away.reading)
        assertFalse(away.complete)
        assertTrue(MergedWork.of(listOf(ListedWork("desk", "desk", work()))).complete)
    }

    @Test
    fun workOfAnOlderComputerOpensItsAgent() {
        val item = WorkItem(id = "agents/p/fix", project = "p", branch = "fix", sessions = listOf("s"))
        val merged = MergedWork.of(listOf(ListedWork("desk", "desk", work(item), outdated = true), ListedWork("laptop", "laptop", work(item))))
        assertEquals(listOf("s", null), merged.items.map { it.session })
    }

    @Test
    fun anOlderComputersWorkIsTheWorktreesItsAgentsAreIn() {
        fun session(id: String, worktree: String?, at: Long) = Session(id = id, projectId = "p", project = "cagents", worktree = worktree, activeAt = at)
        val tree = AgentsTree.of(listOf(session("a", "fix", 3), session("b", null, 9), session("c", "fix", 7)), listOf(Project(id = "p", name = "cagents")))
        val item = branchesOf(tree).items.single()
        assertEquals("fix", item.branch)
        assertEquals(setOf("a", "c"), item.sessions.toSet())
        assertEquals(7, item.touchedAt)
    }

    @Test
    fun pullRequestsWithoutAnAddressStayApart() {
        val item = WorkItem(id = "x", project = "p", pullRequest = request(""))
        assertEquals(2, MergedWork.of(listOf(ListedWork("desk", "desk", work(item)), ListedWork("laptop", "laptop", work(item)))).items.size)
    }

    @Test
    fun aProblemSaysWhoseItIsAmongSeveralComputers() {
        val offline = "GitHub can’t be reached."
        fun problems(vararg all: ListedWork) = MergedWork.of(all.toList()).problems
        assertEquals(listOf(offline), problems(ListedWork("desk", "desk", work(problem = offline))))
        assertEquals(
            listOf("desk, laptop: $offline"),
            problems(ListedWork("desk", "desk", work(problem = offline)), ListedWork("laptop", "laptop", work(problem = offline))),
        )
        assertEquals(
            listOf("laptop: This list may be out of date. It took too long."),
            problems(ListedWork("desk", "desk", work()), ListedWork("laptop", "laptop", work(), failure = "It took too long.")),
        )
    }
}

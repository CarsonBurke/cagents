package dev.cagents.mobile

import dev.cagents.mobile.client.AgentState
import dev.cagents.mobile.client.AgentStates
import dev.cagents.mobile.client.AgentsTree
import dev.cagents.mobile.client.Ask
import dev.cagents.mobile.client.AttentionInbox
import dev.cagents.mobile.client.FoundAgents
import dev.cagents.mobile.protocol.Activity
import dev.cagents.mobile.protocol.Agent
import dev.cagents.mobile.protocol.AgentOwner
import dev.cagents.mobile.protocol.Notice
import dev.cagents.mobile.protocol.NoticeKind
import dev.cagents.mobile.protocol.Project
import dev.cagents.mobile.protocol.ProjectChannel
import dev.cagents.mobile.protocol.Session
import dev.cagents.mobile.protocol.SessionLimit
import dev.cagents.mobile.protocol.Surface
import kotlin.test.Test
import kotlin.test.assertEquals
import kotlin.test.assertTrue

class FindAgentsTest {
    private fun session(
        id: String,
        activity: Activity = Activity.Idle,
        title: String? = null,
        project: String? = "/shop",
        channel: String? = null,
        provider: String? = "claude",
        surface: Surface = Surface.Chat,
        exited: Boolean = false,
        failure: String? = null,
        directory: String? = null,
        owner: String? = null,
    ) = Session(
        id = id,
        lineage = "L$id",
        surface = surface,
        provider = provider,
        providerLabel = if (provider == null) null else "Claude Code",
        title = title,
        projectId = project,
        project = project?.removePrefix("/"),
        channel = channel,
        directory = directory,
        activity = activity,
        exited = exited,
        failure = failure,
        agent = owner?.let { Agent(id = "agent-$id", owner = AgentOwner.Session, ownerLineage = "L$it") },
    )

    private val projects = listOf(
        Project(
            "/shop",
            "shop",
            listOf(
                ProjectChannel("totals", "Invoice totals", worktree = "fix/rounding"),
                ProjectChannel("export", "Export"),
                ProjectChannel("empty", ""),
            ),
        ),
        Project("/atlas", "atlas", emptyList()),
    )

    private val tree = AgentsTree.of(
        listOf(
            session("lead", Activity.Working, "Round half up", channel = "totals"),
            session("review", Activity.Waiting, "Review the rounding", channel = "totals"),
            session("exporter", title = "Export", channel = "export"),
            session("loose", title = "Tidy the changelog"),
            session("helper", Activity.Waiting, "Check the links", owner = "loose"),
            session("shell", project = null, provider = null, directory = "/work/scratch"),
        ),
        projects,
    )

    /** What shows, a line a row: a project, its channels with the tabs beneath them, then its other sessions. */
    private fun FoundAgents.rows(): List<String> = buildList {
        for (project in projects) {
            add(project.project.name)
            for (found in project.channels) {
                add("#" + found.channel.id + found.only?.let { "=${it.id}" }.orEmpty())
                found.tabs.forEach { add("  ${it.id}") }
            }
            project.loose.forEach { entry -> add(entry.session.id); entry.agents.forEach { add("  ${it.id}") } }
        }
        elsewhere.forEach { add("~${it.session.id}") }
    }

    private fun find(query: String, state: AgentState? = null) = FoundAgents.of(tree, query, state, AgentStates.of(tree, emptyList()))

    @Test
    fun withNothingToLookForTheListIsTheWholeTree() {
        assertEquals(
            listOf("shop", "#totals", "#export", "#empty", "loose", "  helper", "atlas", "~shell"),
            find(" ").rows(),
        )
    }

    @Test
    fun aMatchShowsInItsProjectAndChannel() {
        assertEquals(listOf("shop", "#totals", "  review"), find("REVIEW").rows())
        // Its words can be spread over the chat, its channel and its project.
        assertEquals(listOf("shop", "#totals", "  lead"), find("shop half invoice").rows())
        assertEquals(listOf("shop", "loose", "  helper"), find("links").rows())
        assertEquals(listOf("~shell"), find("scratch").rows())
        assertTrue(find("nowhere").isEmpty)
    }

    @Test
    fun aNameThatMatchesShowsWhatItHoldsWithoutRepeatingIt() {
        // By its worktree, with the tab that says so itself.
        assertEquals(listOf("shop", "#totals", "  review"), find("rounding").rows())
        assertEquals(listOf("shop", "#export=exporter"), find("export").rows())
        assertEquals(listOf("atlas"), find("atlas").rows())
        assertEquals(setOf("exporter"), find("export").listed)
    }

    @Test
    fun aStateNarrowsTheWordsAndEachCountsWhatTheWordsMatch() {
        val waiting = find("", AgentState.NeedsYou)
        assertEquals(listOf("shop", "#totals", "  review", "loose", "  helper"), waiting.rows())
        // The helper needs the person, so it counts beside its owner, which it holds up.
        assertEquals(mapOf(AgentState.NeedsYou to 2, AgentState.Working to 2, AgentState.Done to 1), waiting.counts)
        assertEquals(listOf("shop", "#totals", "  lead"), find("totals", AgentState.Working).rows())
        assertEquals(mapOf(AgentState.NeedsYou to 1, AgentState.Working to 1), find("totals", AgentState.Done).counts)
        assertTrue(find("totals", AgentState.Done).isEmpty)
    }

    @Test
    fun tellsAgentsApartAsTheDesktopsAgentsPageDoes() {
        val failed = session("failed", failure = "Out of memory")
        val cleared = session("cleared", failure = "Usage limit reached")
        val tree = AgentsTree.of(
            listOf(
                failed,
                session("limited", failure = "Usage limit reached").copy(limit = SessionLimit()),
                cleared,
                session("cut", exited = true),
                session("ended", exited = true),
                session("quiet", Activity.Unknown, surface = Surface.Terminal),
                session("plain", Activity.Working, provider = null, surface = Surface.Terminal),
                session("owner"),
                session("busy", Activity.Working, owner = "owner"),
            ),
            projects,
        )
        val states = AgentStates.of(
            tree,
            listOf(Notice(id = "n1", kind = NoticeKind.Interrupted, session = "cut"), Notice(id = "n2", kind = NoticeKind.Succeeded, session = "ended")),
            dismissed = setOf(AttentionInbox.quietKey("cleared")),
        )
        assertEquals(
            mapOf(
                "failed" to AgentState.NotFinished,
                "limited" to AgentState.NotFinished,
                "cleared" to AgentState.Done,
                "cut" to AgentState.NotFinished,
                "ended" to AgentState.Done,
                "quiet" to AgentState.Working,
                // Its helper is still at it, and is part of its work.
                "owner" to AgentState.Working,
            ),
            states.bySession,
        )
        assertEquals(mapOf("cut" to Ask.Interrupted), states.stopped)
    }
}

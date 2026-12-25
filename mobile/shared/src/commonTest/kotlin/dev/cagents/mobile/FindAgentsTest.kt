package dev.cagents.mobile

import dev.cagents.mobile.client.AgentsTree
import dev.cagents.mobile.client.FoundAgents
import dev.cagents.mobile.protocol.Activity
import dev.cagents.mobile.protocol.Agent
import dev.cagents.mobile.protocol.AgentOwner
import dev.cagents.mobile.protocol.Project
import dev.cagents.mobile.protocol.ProjectChannel
import dev.cagents.mobile.protocol.Session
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

    private fun find(query: String) = FoundAgents.of(tree, query)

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
}

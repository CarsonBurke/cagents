package dev.cagents.mobile

import dev.cagents.mobile.client.AgentsTree
import dev.cagents.mobile.protocol.Activity
import dev.cagents.mobile.protocol.Agent
import dev.cagents.mobile.protocol.AgentOwner
import dev.cagents.mobile.protocol.Project
import dev.cagents.mobile.protocol.ProjectChannel
import dev.cagents.mobile.protocol.Session
import kotlin.test.Test
import kotlin.test.assertEquals
import kotlin.test.assertTrue

class AgentsTreeTest {
    private fun session(
        id: String,
        activity: Activity = Activity.Idle,
        at: Long = 0,
        project: String? = null,
        channel: String? = null,
        exited: Boolean = false,
        owner: String? = null,
        name: String? = null,
    ) = Session(
        id = id,
        lineage = "L$id",
        activity = activity,
        activeAt = at,
        projectId = project,
        project = name,
        channel = channel,
        exited = exited,
        agent = owner?.let { Agent(id = "agent-$id", owner = AgentOwner.Session, ownerLineage = "L$it") },
    )

    private val projects = listOf(
        Project("/docs", "docs", listOf(ProjectChannel("c-docs", "Guides"))),
        Project(
            "/app",
            "app",
            listOf(ProjectChannel("c-new", "Newest"), ProjectChannel("c-fix", "Fix", worktree = "fix/rounding"), ProjectChannel("c-empty", "")),
        ),
    )

    @Test
    fun keepsTheSidebarsProjectAndChannelOrder() {
        val tree = AgentsTree.of(
            listOf(
                session("a", project = "/app", channel = "c-fix"),
                session("b", project = "/docs", channel = "c-docs"),
                session("c", project = "/app", channel = "c-new"),
            ),
            projects,
        )
        assertEquals(listOf("docs", "app"), tree.projects.map { it.name })
        assertEquals(listOf("c-new", "c-fix", "c-empty"), tree.projects[1].channels.map { it.id })
        assertEquals("fix/rounding", tree.projects[1].channels[1].worktree)
        // An empty channel is still listed, as the sidebar lists it.
        assertTrue(tree.projects[1].channels[2].entries.isEmpty())
        assertEquals(listOf("a"), tree.projects[1].channels[1].entries.map { it.session.id })
    }

    @Test
    fun aChannelNotNamedYetIsCalledAfterItsFirstChat() {
        val chats = listOf(
            session("a", project = "/app", channel = "c-empty").copy(title = ""),
            session("b", project = "/app", channel = "c-empty").copy(title = "Round the totals"),
            session("c", project = "/app", channel = "c-fix").copy(title = "Something else"),
        )
        val named = AgentsTree.of(chats, projects).projects[1].channels
        assertEquals(listOf("Newest", "Fix", "Round the totals"), named.map { it.title })
        assertEquals("", AgentsTree.of(emptyList(), projects).projects[1].channels.last().title)
    }

    @Test
    fun keepsTheComputersOrderOfAChannelsSessionsWhateverTheirState() {
        val tree = AgentsTree.of(
            listOf(
                session("idle-old", Activity.Idle, 1, "/app", "c-new"),
                session("ended", Activity.Unknown, 9, "/app", "c-new", exited = true),
                session("waits", Activity.Waiting, 2, "/app", "c-new"),
                session("works", Activity.Working, 3, "/app", "c-new"),
            ),
            projects,
        )
        assertEquals(
            listOf("idle-old", "ended", "waits", "works"),
            tree.projects[1].channels[0].entries.map { it.session.id },
        )
    }

    @Test
    fun placesSessionsOutsideChannelsAfterThemAndUnknownOnesElsewhere() {
        val tree = AgentsTree.of(
            listOf(
                session("loose", project = "/app"),
                session("gone-channel", project = "/app", channel = "c-deleted"),
                session("shell"),
                session("other-project", project = "/closed"),
                // Moved into another project's channel: shown where its channel is.
                session("moved", project = "/app", channel = "c-docs"),
            ),
            projects,
        )
        assertEquals(listOf("loose", "gone-channel"), tree.projects[1].loose.map { it.session.id })
        assertEquals(listOf("moved"), tree.projects[0].channels[0].entries.map { it.session.id })
        assertEquals(setOf("shell", "other-project"), tree.elsewhere.map { it.session.id }.toSet())
    }

    @Test
    fun nestsAgentsAndMarksThemOnTheirGroups() {
        val tree = AgentsTree.of(
            listOf(
                session("lead", Activity.Working, 1, "/app", "c-new"),
                session("helper", Activity.Waiting, 2, "/app", "c-fix", owner = "lead"),
                session("done", Activity.Idle, 3, "/app", "c-new", exited = true),
            ),
            projects,
        )
        val channel = tree.projects[1].channels[0]
        assertEquals(listOf("helper"), channel.entries.first().agents.map { it.id })
        // The ended session isn't live; the agent's wait outranks its owner's work.
        assertEquals(2, channel.mark().live)
        assertEquals("helper", channel.mark().about?.id)
        assertEquals(channel.mark(), tree.projects[1].mark())
    }

    @Test
    fun anOlderComputerGroupsByProjectName() {
        val tree = AgentsTree.of(
            listOf(session("a", name = "web"), session("b", name = "api"), session("c")),
            projects = null,
        )
        assertEquals(listOf("api", "web"), tree.projects.map { it.name })
        assertTrue(tree.projects.all { it.channels.isEmpty() })
        assertEquals(listOf("c"), tree.elsewhere.map { it.session.id })
    }

    @Test
    fun projectsWhoseNamesDifferOnlyInCaseKeepEachTheirAgents() {
        val tree = AgentsTree.of(
            listOf(session("a", name = "api"), session("b", name = "API"), session("c", name = "Web"), session("d", name = "api")),
            projects = null,
        )
        assertEquals(listOf("API", "api", "Web"), tree.projects.map { it.name })
        assertEquals(listOf(listOf("b"), listOf("a", "d"), listOf("c")), tree.projects.map { group -> group.loose.map { it.session.id }.sorted() })
    }

    @Test
    fun countsTheProvidersThatRunItsSessions() {
        val tree = AgentsTree.of(
            listOf(
                session("a", project = "/app").copy(providerLabel = "Claude Code"),
                session("b", project = "/app", owner = "a").copy(providerLabel = "Codex"),
                session("c").copy(providerLabel = "Claude Code"),
            ),
            projects,
        )
        assertEquals(2, tree.providers)
        assertEquals(3, tree.sessions.size)
    }
}

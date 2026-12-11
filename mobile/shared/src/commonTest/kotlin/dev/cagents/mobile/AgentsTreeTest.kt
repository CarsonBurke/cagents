package dev.cagents.mobile

import dev.cagents.mobile.client.AgentsTree
import dev.cagents.mobile.client.ProjectItem
import dev.cagents.mobile.client.Tally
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
    fun ordersAChannelsSessionsWhatNeedsYouFirst() {
        val tree = AgentsTree.of(
            listOf(
                session("idle-old", Activity.Idle, 1, "/app", "c-new"),
                session("idle-new", Activity.Idle, 5, "/app", "c-new"),
                session("ended", Activity.Unknown, 9, "/app", "c-new", exited = true),
                session("waits", Activity.Waiting, 2, "/app", "c-new"),
                session("works", Activity.Working, 3, "/app", "c-new"),
            ),
            projects,
        )
        assertEquals(
            listOf("waits", "works", "idle-new", "idle-old", "ended"),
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
        assertEquals(listOf("gone-channel", "loose"), tree.projects[1].loose.map { it.session.id })
        assertEquals(listOf("moved"), tree.projects[0].channels[0].entries.map { it.session.id })
        assertEquals(setOf("shell", "other-project"), tree.elsewhere.map { it.session.id }.toSet())
    }

    @Test
    fun nestsAgentsAndCountsThemInTheGroupsTally() {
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
        assertEquals(Tally(sessions = 3, working = 1, waiting = 1), channel.tally)
        assertEquals(channel.tally, tree.projects[1].tally)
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
    fun followingLeavesOutChannelsAndProjectsWithoutAgents() {
        val tree = AgentsTree.of(listOf(session("a", project = "/app", channel = "c-fix")), projects).following()
        // "docs" holds no agent, nor do "app"'s other channels.
        assertEquals(listOf("app"), tree.projects.map { it.name })
        assertEquals(listOf("c-fix"), tree.projects.single().channels.map { it.id })
        assertTrue(AgentsTree.of(emptyList(), projects).following().isEmpty)
        // A project with only sessions outside its channels stays.
        val loose = AgentsTree.of(listOf(session("l", project = "/docs")), projects).following()
        assertEquals(listOf("docs"), loose.projects.map { it.name })
        assertTrue(loose.projects.single().channels.isEmpty())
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

    @Test
    fun followingPutsWhatNeedsYouFirstThenWhatWorksKeepingTheSidebarsOrderAmongEquals() {
        val many = listOf(
            Project("/idle", "idle", listOf(ProjectChannel("c-idle", "Idle"))),
            Project("/busy", "busy", listOf(ProjectChannel("c-busy", "Busy"))),
            Project(
                "/asks",
                "asks",
                listOf(ProjectChannel("c-quiet", "Quiet"), ProjectChannel("c-works", "Works"), ProjectChannel("c-asks", "Asks")),
            ),
            Project("/busy2", "busy2", listOf(ProjectChannel("c-busy2", "Busy too"))),
        )
        val tree = AgentsTree.of(
            listOf(
                session("i", Activity.Idle, 9, "/idle", "c-idle"),
                session("b", Activity.Working, 1, "/busy", "c-busy"),
                session("q", Activity.Idle, 1, "/asks", "c-quiet"),
                session("w", Activity.Working, 1, "/asks", "c-works"),
                // Exited, it no longer waits on anyone.
                session("x", Activity.Waiting, 1, "/asks", "c-quiet", exited = true),
                session("lead", Activity.Idle, 1, "/asks", "c-asks"),
                // An agent the lead started waits: its channel needs the person.
                session("helper", Activity.Waiting, 1, "/asks", "c-asks", owner = "lead"),
                session("b2", Activity.Working, 2, "/busy2", "c-busy2"),
            ),
            many,
        ).following()
        assertEquals(listOf("asks", "busy", "busy2", "idle"), tree.projects.map { it.name })
        assertEquals(
            listOf("c-asks", "c-works", "c-quiet"),
            tree.projects[0].byUrgency.map { (it as ProjectItem.Channel).channel.id },
        )
    }

    @Test
    fun aChannelOfOneSessionStandsForIt() {
        val tree = AgentsTree.of(
            listOf(
                session("solo", project = "/docs", channel = "c-docs"),
                session("lead", project = "/app", channel = "c-new"),
                session("helper", project = "/app", channel = "c-new", owner = "lead"),
                session("one", project = "/app", channel = "c-fix"),
                session("two", project = "/app", channel = "c-fix"),
            ),
            projects,
        )
        assertEquals("solo", tree.projects[0].channels[0].only?.session?.id)
        // A session with agents beneath it needs the channel's header, as do two sessions.
        assertEquals(null, tree.projects[1].channels[0].only)
        assertEquals(null, tree.projects[1].channels[1].only)
    }

    @Test
    fun aWaitingSessionOutsideEveryChannelComesBeforeQuieterChannels() {
        val tree = AgentsTree.of(
            listOf(
                session("idle", Activity.Idle, 1, "/app", "c-new"),
                session("works", Activity.Working, 1, "/app", "c-fix"),
                session("asks", Activity.Waiting, 1, "/app"),
                session("quiet", Activity.Idle, 1, "/app"),
            ),
            projects,
        ).following()
        val order = tree.projects.single().byUrgency.map {
            when (it) {
                is ProjectItem.Channel -> it.channel.id
                is ProjectItem.Loose -> it.entry.session.id
            }
        }
        assertEquals(listOf("asks", "c-fix", "c-new", "quiet"), order)
    }
}

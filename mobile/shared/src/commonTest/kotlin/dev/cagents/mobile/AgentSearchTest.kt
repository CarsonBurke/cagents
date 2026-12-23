package dev.cagents.mobile

import dev.cagents.mobile.client.AgentMatches
import dev.cagents.mobile.client.AgentSearch
import dev.cagents.mobile.client.AgentState
import dev.cagents.mobile.client.AgentsTree
import dev.cagents.mobile.client.AttentionInbox
import dev.cagents.mobile.protocol.Activity
import dev.cagents.mobile.protocol.Agent
import dev.cagents.mobile.protocol.AgentOwner
import dev.cagents.mobile.protocol.Project
import dev.cagents.mobile.protocol.ProjectChannel
import dev.cagents.mobile.protocol.Session
import kotlin.test.Test
import kotlin.test.assertEquals
import kotlin.test.assertFalse
import kotlin.test.assertTrue

class AgentSearchTest {
    private fun session(
        id: String,
        title: String,
        activity: Activity = Activity.Idle,
        channel: String? = null,
        project: String? = "/shop",
        provider: String = "Claude Code",
        worktree: String? = null,
        exited: Boolean = false,
        failure: String? = null,
        owner: String? = null,
        directory: String? = null,
    ) = Session(
        id = id, lineage = "L$id", title = title, activity = activity, channel = channel, projectId = project,
        project = project?.removePrefix("/")?.replaceFirstChar(Char::uppercase), directory = directory,
        provider = provider.lowercase(), providerLabel = provider, worktree = worktree, exited = exited, failure = failure,
        agent = owner?.let { Agent(id = "agent-$id", owner = AgentOwner.Session, ownerLineage = "L$it") },
    )

    private val broken = session("broken", "Upload the backup", project = "/journal", failure = "Out of credit")
    private val tree = AgentsTree.of(
        listOf(
            session("totals", "Fix the invoice totals", Activity.Working, "c-totals", worktree = "fix/totals"),
            session("review", "Check the rounding", Activity.Waiting, "c-totals", provider = "Codex"),
            session("login", "Repair the login page", channel = "c-login"),
            session("notes", "Write release notes"),
            session("helper", "Read the changelog", Activity.Working, owner = "notes"),
            broken,
            session("shell", "Watch the logs", project = null, exited = true),
            session("unnamed", "", Activity.Unknown, project = null, directory = "/home/me/tools/"),
        ),
        listOf(
            Project("/shop", "Shop", listOf(ProjectChannel("c-totals", "Invoices", "fix/totals"), ProjectChannel("c-login", "Login"), ProjectChannel("c-empty", "Ideas"))),
            Project("/journal", "Journal", listOf()),
            Project("/blank", "Blank slate", listOf(ProjectChannel("c-new", ""))),
            Project("/bare", "Bare", listOf()),
        ),
    )

    private fun find(query: String, vararg states: AgentState) = AgentSearch(query, states.toSet()).find(tree)

    /** What is listed, by the name of each row's place. */
    private fun AgentMatches.rows(): List<String> =
        projects.flatMap { project ->
            project.channels.flatMap { channel -> listOf("#${channel.channel.title}") + channel.sessions.map { "#${channel.channel.title}/${it.id}" } } +
                project.loose.flatMap { loose -> listOf(loose.session.id) + loose.agents.map { "${loose.session.id}/${it.id}" } }
        } + elsewhere.map { it.session.id }

    @Test
    fun nothingAskedForNarrowsNothing() {
        assertFalse(AgentSearch("  ").active)
        assertTrue(AgentSearch("a").active)
        assertTrue(AgentSearch(states = setOf(AgentState.Idle)).active)
    }

    @Test
    fun everyWordIsFoundInAnyOfASessionsNames() {
        assertEquals(listOf("#Invoices", "#Invoices/review"), find("rounding").rows())
        // Its title and its provider, then its project and its channel, whatever their order and case.
        assertEquals(listOf("#Invoices", "#Invoices/review"), find("CODEX round").rows())
        assertEquals(listOf("#Invoices", "#Invoices/review"), find("codex shop invoices").rows())
        assertTrue(find("rounding login").isEmpty)
    }

    @Test
    fun aChannelFoundByItsOwnNamesStandsForItsSessions() {
        assertEquals(listOf("#Invoices"), find("invoices").rows())
        assertEquals(listOf("#Ideas"), find("ideas").rows())
        assertEquals(listOf("#Invoices", "#Login", "#Ideas"), find("shop").projects.single().channels.map { "#${it.channel.title}" })
        // The project and the worktree are its sessions' too, but that is where they are, not what they are called.
        assertEquals(listOf("#Invoices", "#Login", "#Ideas", "notes", "notes/helper"), find("shop").rows())
        assertEquals(listOf("#Invoices"), find("fix/totals").rows())
        assertEquals(listOf("#Invoices", "#Invoices/totals"), find("shop invoice").rows().minus("#Login"))
    }

    @Test
    fun whatIsListedIsFoundByTheNameItIsListedUnder() {
        // A project without channels or sessions, unless a state is asked for, which it has none of.
        assertEquals(listOf("Bare"), find("bare").projects.map { it.project.name })
        assertTrue(find("bare", AgentState.Idle).isEmpty)
        // A channel not named yet, and a session outside every project called by its folder.
        assertEquals(listOf("#"), find("new channel").rows())
        assertEquals(listOf("unnamed"), find("claude code tools").rows())
    }

    @Test
    fun aChannelsOnlySessionIsListedWhenOnlyItIsFound() {
        assertEquals(listOf("#Login"), find("login").rows())
        assertEquals(listOf("#Login", "#Login/login"), find("repair").rows())
        assertEquals(listOf("#Login"), find("", AgentState.Idle).projects[0].channels.map { "#${it.channel.title}" })
    }

    @Test
    fun anAgentIsListedUnderTheSessionThatStartedIt() {
        val found = find("changelog").projects.single().loose.single()
        assertEquals("notes", found.session.id)
        assertFalse(found.found)
        assertEquals(listOf("helper"), found.agents.map { it.id })
        assertTrue(find("notes").projects.single().loose.single().found)
    }

    @Test
    fun statesNarrowWhatTheWordsFind() {
        assertEquals(listOf("#Invoices", "#Invoices/totals", "notes", "notes/helper"), find("", AgentState.Working).rows())
        assertEquals(listOf("#Invoices", "#Invoices/totals"), find("invoice", AgentState.Working).rows())
        assertEquals(listOf("#Invoices", "#Invoices/totals", "#Invoices/review"), find("invoice", AgentState.Working, AgentState.NeedsYou).rows())
        assertEquals(listOf("shell"), find("", AgentState.Exited).rows())
        // An empty channel is in no state.
        assertTrue(find("ideas", AgentState.Idle).isEmpty)
    }

    @Test
    fun countsAreWhatTheWordsFindInEachStateWhicheverIsChosen() {
        val all = mapOf(AgentState.Working to 2, AgentState.NeedsYou to 1, AgentState.Idle to 2, AgentState.Failed to 1, AgentState.Exited to 1)
        assertEquals(all, find("").counts)
        assertEquals(all, find("", AgentState.Failed).counts)
        assertEquals(mapOf(AgentState.Working to 1, AgentState.NeedsYou to 1), find("invoices", AgentState.Exited).counts)
    }

    @Test
    fun aFailureClearedInAttentionIsOneNoMore() {
        val cleared = setOf(AttentionInbox.problemKey(broken)!!)
        assertEquals(AgentState.Failed, AgentState.of(broken))
        assertEquals(AgentState.Idle, AgentState.of(broken, cleared))
        assertTrue(AgentSearch(states = setOf(AgentState.Failed)).find(tree, cleared).isEmpty)
    }
}

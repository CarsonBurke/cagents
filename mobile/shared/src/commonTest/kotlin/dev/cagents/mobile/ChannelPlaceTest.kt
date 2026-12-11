package dev.cagents.mobile

import dev.cagents.mobile.client.AgentsTree
import dev.cagents.mobile.client.AttentionInbox
import dev.cagents.mobile.client.ChannelPlace
import dev.cagents.mobile.client.place
import dev.cagents.mobile.client.placeOf
import dev.cagents.mobile.protocol.Activity
import dev.cagents.mobile.protocol.Agent
import dev.cagents.mobile.protocol.AgentOwner
import dev.cagents.mobile.protocol.Project
import dev.cagents.mobile.protocol.ProjectChannel
import dev.cagents.mobile.protocol.Session
import dev.cagents.mobile.protocol.WaitingFor
import kotlin.test.Test
import kotlin.test.assertEquals
import kotlin.test.assertNull

class ChannelPlaceTest {
    private fun session(
        id: String,
        activity: Activity = Activity.Idle,
        project: String? = "/app",
        channel: String? = null,
        owner: String? = null,
        waitingFor: WaitingFor? = null,
        failure: String? = null,
    ) = Session(
        id = id,
        lineage = "L$id",
        provider = "claude",
        activity = activity,
        waitingFor = waitingFor,
        failure = failure,
        projectId = project,
        channel = channel,
        agent = owner?.let { Agent(id = "agent-$id", owner = AgentOwner.Session, ownerLineage = "L$it") },
    )

    private val projects = listOf(
        Project("/app", "app", listOf(ProjectChannel("fix", "Fix"), ProjectChannel("empty", ""))),
    )

    private val tree = AgentsTree.of(
        listOf(
            session("a", channel = "fix"),
            session("b", channel = "fix", activity = Activity.Waiting, waitingFor = WaitingFor.Question),
            session("helper", owner = "a"),
            session("loose"),
            session("loose-helper", owner = "loose"),
            session("stray", project = null),
        ),
        projects,
    )

    @Test
    fun aChannelsTabsAreItsSessionsEachFollowedByTheAgentsItStarted() {
        val place = tree.place(ChannelPlace.channelKey("fix"))!!
        assertEquals("Fix", place.channel?.title)
        assertEquals("app", place.project?.name)
        assertEquals(listOf("a", "helper", "b"), place.tabs.map { it.id })
        assertEquals(emptyList(), tree.place(ChannelPlace.channelKey("empty"))!!.tabs)
    }

    @Test
    fun aSessionOutsideEveryChannelIsAPlaceOfItsOwn() {
        val loose = tree.place(ChannelPlace.sessionKey("loose"))!!
        assertNull(loose.channel)
        assertEquals("app", loose.project?.name)
        assertEquals(listOf("loose", "loose-helper"), loose.tabs.map { it.id })
        val stray = tree.place(ChannelPlace.sessionKey("stray"))!!
        assertNull(stray.project)
        assertEquals(listOf("stray"), stray.tabs.map { it.id })
    }

    @Test
    fun aPlaceThatIsGoneIsNone() {
        assertNull(tree.place(ChannelPlace.channelKey("closed")))
        assertNull(tree.place(ChannelPlace.sessionKey("ended-and-gone")))
        // An agent another session started is a tab of that session's place, not a place itself.
        assertNull(tree.place(ChannelPlace.sessionKey("loose-helper")))
        assertNull(tree.place("pane/loose"))
    }

    @Test
    fun findsThePlaceThatShowsASession() {
        assertEquals(ChannelPlace.channelKey("fix"), tree.placeOf("b"))
        assertEquals(ChannelPlace.channelKey("fix"), tree.placeOf("helper"))
        assertEquals(ChannelPlace.sessionKey("loose"), tree.placeOf("loose-helper"))
        assertEquals(ChannelPlace.sessionKey("stray"), tree.placeOf("stray"))
        assertNull(tree.placeOf("unlisted"))
    }

    @Test
    fun opensOnTheTabMostInNeedOfThePersonElseTheFirst() {
        assertEquals("b", tree.place(ChannelPlace.channelKey("fix"))!!.opening()?.id)
        assertEquals("loose", tree.place(ChannelPlace.sessionKey("loose"))!!.opening()?.id)
        assertNull(tree.place(ChannelPlace.channelKey("empty"))!!.opening())
        // A problem cleared in Attention doesn't pull the channel to its tab.
        val failed = session("f", channel = "fix", failure = "Usage limit reached")
        val withFailure = AgentsTree.of(listOf(session("a", channel = "fix"), failed), projects)
        val place = withFailure.place(ChannelPlace.channelKey("fix"))!!
        assertEquals("f", place.opening()?.id)
        assertEquals("a", place.opening(setOf(AttentionInbox.problemKey(failed)!!))?.id)
    }
}

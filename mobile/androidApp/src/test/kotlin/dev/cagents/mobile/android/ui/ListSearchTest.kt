package dev.cagents.mobile.android.ui

import dev.cagents.mobile.client.AgentSearch
import dev.cagents.mobile.client.AgentState
import kotlin.test.Test
import kotlin.test.assertEquals

class ListSearchTest {
    @Test
    fun nothingFoundSaysWhatWasAskedFor() {
        assertEquals("No project, channel, worktree or agent is called “zebra”.", nothingFound(AgentSearch(" zebra ")))
        assertEquals("Nothing is working now.", nothingFound(AgentSearch(states = setOf(AgentState.Working))))
        assertEquals(
            "Nothing called “zebra” is waiting for you, failed or idle.",
            nothingFound(AgentSearch("zebra", setOf(AgentState.Idle, AgentState.NeedsYou, AgentState.Failed))),
        )
    }
}

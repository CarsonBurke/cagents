package dev.cagents.mobile.android

import dev.cagents.mobile.android.push.AgentsChrome
import dev.cagents.mobile.android.push.LockScreenContent.AsSystemDecides
import dev.cagents.mobile.android.push.LockScreenContent.NeedsYouOnly
import kotlin.test.Test
import kotlin.test.assertEquals

class AgentsChromeTest {
    @Test
    fun nothingOutlivesTheAgentsNotifications() {
        // The last one opened, dismissed, or taken down with its bundle.
        assertEquals(AgentsChrome(summary = null, notice = false), AgentsChrome.of(0, AsSystemDecides))
        assertEquals(AgentsChrome(summary = null, notice = false), AgentsChrome.of(0, NeedsYouOnly))
    }

    @Test
    fun theAppLocksNoticeShowsOnlyWithTheAppLockOn() {
        assertEquals(AgentsChrome(summary = "An agent needs you", notice = false), AgentsChrome.of(1, AsSystemDecides))
        assertEquals(AgentsChrome(summary = "An agent needs you", notice = true), AgentsChrome.of(1, NeedsYouOnly))
    }

    @Test
    fun theSummaryCountsTheAgents() {
        assertEquals(AgentsChrome(summary = "8 agents need you", notice = true), AgentsChrome.of(8, NeedsYouOnly))
        assertEquals(AgentsChrome(summary = "2 agents need you", notice = false), AgentsChrome.of(2, AsSystemDecides))
    }
}

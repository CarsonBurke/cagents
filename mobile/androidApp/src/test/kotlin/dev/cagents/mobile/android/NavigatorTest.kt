package dev.cagents.mobile.android

import androidx.compose.runtime.mutableStateOf
import androidx.navigation3.runtime.NavBackStack
import androidx.navigation3.runtime.NavKey
import dev.cagents.mobile.android.ui.AgentsRoute
import dev.cagents.mobile.android.ui.ConversationRoute
import dev.cagents.mobile.android.ui.Destination
import dev.cagents.mobile.android.ui.Navigator
import dev.cagents.mobile.android.ui.PairingRoute
import dev.cagents.mobile.android.ui.SettingsRoute
import kotlin.test.Test
import kotlin.test.assertEquals
import kotlin.test.assertFalse
import kotlin.test.assertTrue

class NavigatorTest {
    private fun navigator(start: Destination = Destination.Agents) = Navigator(
        mutableStateOf(start),
        Destination.entries.associateWith { NavBackStack<NavKey>(it.root) },
    )

    @Test
    fun backLeavesAConversationThenReturnsToAgentsFromAnotherDestination() {
        val nav = navigator()
        nav.select(Destination.Attention)
        nav.openConversation("s1")
        assertEquals(ConversationRoute("s1", Destination.Attention), nav.top)
        assertEquals(listOf(Destination.Agents, Destination.Attention), nav.shown)

        nav.back()
        assertEquals(Destination.Attention, nav.destination)
        nav.back()
        assertEquals(Destination.Agents, nav.destination)
        assertEquals(AgentsRoute, nav.top)
    }

    @Test
    fun eachDestinationKeepsItsPlaceAndReselectingGoesToItsTop() {
        val nav = navigator()
        nav.openConversation("s1")
        nav.select(Destination.Work)
        nav.select(Destination.Agents)
        assertEquals(ConversationRoute("s1"), nav.top)
        nav.select(Destination.Agents)
        assertEquals(AgentsRoute, nav.top)
    }

    @Test
    fun openingAnotherConversationReplacesTheOneBesideTheList() {
        val nav = navigator()
        nav.openConversation("s1")
        nav.openConversation("s2")
        nav.openConversation("s2")
        assertEquals(listOf<NavKey>(AgentsRoute, ConversationRoute("s2")), nav.stacks.getValue(Destination.Agents).toList())
    }

    @Test
    fun pairingAgainClearsPairingScreensButKeepsEachTop() {
        val nav = navigator(Destination.Settings)
        nav.push(PairingRoute(1))
        nav.removeAll { it is PairingRoute }
        nav.push(PairingRoute(2))
        assertEquals(listOf<NavKey>(SettingsRoute, PairingRoute(2)), nav.stacks.getValue(Destination.Settings).toList())
    }

    @Test
    fun hostKeyWarningsWaitWhilePairing() {
        val nav = navigator()
        assertTrue(nav.showsHostKeyDialogs)
        nav.select(Destination.Settings)
        nav.push(PairingRoute(offer = 3))
        assertFalse(nav.showsHostKeyDialogs)
        // Cancelled: the warning about the computer still set up shows again.
        nav.back()
        assertTrue(nav.showsHostKeyDialogs)
    }
}

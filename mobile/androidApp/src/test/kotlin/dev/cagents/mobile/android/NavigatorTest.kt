package dev.cagents.mobile.android

import androidx.compose.runtime.mutableStateOf
import androidx.navigation3.runtime.NavBackStack
import androidx.navigation3.runtime.NavKey
import dev.cagents.mobile.android.ui.ProjectsRoute
import dev.cagents.mobile.android.ui.AttentionRoute
import dev.cagents.mobile.android.ui.ChannelRoute
import dev.cagents.mobile.android.ui.ConversationRoute
import dev.cagents.mobile.android.ui.Destination
import dev.cagents.mobile.android.ui.Navigator
import dev.cagents.mobile.android.ui.PairingRoute
import dev.cagents.mobile.android.ui.ReturnFocus
import dev.cagents.mobile.android.ui.SettingsRoute
import dev.cagents.mobile.android.ui.WorkItemRoute
import kotlin.test.Test
import kotlin.test.assertEquals
import kotlin.test.assertFalse
import kotlin.test.assertNull
import kotlin.test.assertTrue

class NavigatorTest {
    private fun navigator(start: Destination = Destination.Projects) = Navigator(
        mutableStateOf(start),
        Destination.entries.associateWith { NavBackStack<NavKey>(it.root) },
    )

    @Test
    fun backLeavesAConversationThenReturnsToAgentsFromAnotherDestination() {
        val nav = navigator()
        nav.select(Destination.Attention)
        nav.openConversation("s1")
        assertEquals(ConversationRoute("s1", Destination.Attention), nav.top)
        assertEquals(listOf(Destination.Projects, Destination.Attention), nav.shown)

        nav.back()
        assertEquals(Destination.Attention, nav.destination)
        nav.back()
        assertEquals(Destination.Projects, nav.destination)
        assertEquals(ProjectsRoute, nav.top)
    }

    @Test
    fun eachDestinationKeepsItsPlaceAndReselectingGoesToItsTop() {
        val nav = navigator()
        nav.openConversation("s1")
        nav.select(Destination.Work)
        nav.select(Destination.Projects)
        assertEquals(ConversationRoute("s1"), nav.top)
        nav.select(Destination.Projects)
        assertEquals(ProjectsRoute, nav.top)
    }

    @Test
    fun aSessionThatGoesOnUnderAnotherIdStaysOpen() {
        val nav = navigator()
        nav.openConversation("s1")
        nav.select(Destination.Attention)
        nav.openChannel("channel/c", "s1")
        nav.showTab(Destination.Attention, "channel/c", "s1")
        nav.select(Destination.Work)
        nav.openChannel("session/s1", "s1")
        nav.follow("s1", "s2")
        assertEquals(ConversationRoute("s2"), nav.stacks.getValue(Destination.Projects).last())
        val channel = nav.stacks.getValue(Destination.Attention).last() as ChannelRoute
        assertEquals(listOf<String?>("channel/c", "s2", "s2"), listOf(channel.place, channel.tab, channel.marked))
        assertEquals("session/s2", (nav.top as ChannelRoute).place)
    }

    @Test
    fun openingAnotherConversationReplacesTheOneBesideTheList() {
        val nav = navigator()
        nav.openConversation("s1")
        nav.openConversation("s2")
        nav.openConversation("s2")
        assertEquals(listOf<NavKey>(ProjectsRoute, ConversationRoute("s2")), nav.stacks.getValue(Destination.Projects).toList())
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

    @Test
    fun escapeClosesTheConversationAndNamesItsRowButNeverLeavesTheApp() {
        // #6858: a keyboard-only tablet closes the pane beside the list with Esc.
        val nav = navigator()
        val returning = ReturnFocus()
        nav.select(Destination.Attention)
        nav.openConversation("s1")

        assertTrue(nav.escape(returning))
        assertEquals(AttentionRoute, nav.top)
        assertEquals("s1", returning.row)

        returning.row = null
        assertTrue(nav.escape(returning))
        assertEquals(Destination.Projects, nav.destination)
        assertNull(returning.row)
        assertFalse(nav.escape(returning))
        assertEquals(ProjectsRoute, nav.top)
    }

    @Test
    fun escapeDuringSetupStaysOnSetup() {
        // Only setup shows until the app is set up: a hidden switch to Agents
        // would take the next "Pair by scanning a code" there too.
        val nav = navigator(Destination.Settings)
        val returning = ReturnFocus()
        assertFalse(nav.escape(returning, setUp = false))
        assertEquals(Destination.Settings, nav.destination)
        // Pairing over setup still closes.
        nav.push(PairingRoute())
        assertTrue(nav.escape(returning, setUp = false))
        assertEquals(SettingsRoute, nav.top)
    }

    @Test
    fun openingAChannelReplacesWhatIsBesideTheListAndAnotherTabKeepsItsPlace() {
        val nav = navigator()
        nav.openConversation("s1")
        nav.openChannel("channel/fix")
        nav.openChannel("channel/fix")
        assertEquals(listOf<NavKey>(ProjectsRoute, ChannelRoute("channel/fix")), nav.stacks.getValue(Destination.Projects).toList())
        nav.openChannel("channel/fix", tab = "s2")
        assertEquals(listOf<NavKey>(ProjectsRoute, ChannelRoute("channel/fix", "s2", ask = 1)), nav.stacks.getValue(Destination.Projects).toList())
        // Asking for the same tab again, as after swiping off it, is a new ask.
        nav.openChannel("channel/fix", tab = "s2")
        assertEquals(ChannelRoute("channel/fix", "s2", ask = 2), nav.top)
        // The channel's own row keeps the tab showing.
        nav.openChannel("channel/fix")
        assertEquals(ChannelRoute("channel/fix", "s2", ask = 2), nav.top)
        nav.openChannel("channel/other", tab = "s4")
        assertEquals(listOf<NavKey>(ProjectsRoute, ChannelRoute("channel/other", "s4")), nav.stacks.getValue(Destination.Projects).toList())
        nav.select(Destination.Attention)
        nav.openChannel("session/s3", tab = "s3")
        assertEquals(ChannelRoute("session/s3", "s3", Destination.Attention), nav.top)
    }

    @Test
    fun escapeClosesAChannelAndNamesItsRow() {
        val nav = navigator()
        val returning = ReturnFocus()
        nav.openChannel("channel/fix", tab = "s1")
        assertTrue(nav.escape(returning))
        assertEquals(ProjectsRoute, nav.top)
        assertEquals("channel/fix", returning.row)
    }

    @Test
    fun aSessionOpensOnItsTabOfItsPlaceAndBackReturnsToTheListItCameFrom() {
        val nav = navigator()
        val returning = ReturnFocus()
        nav.select(Destination.Attention)
        nav.openSession("s1", place = "channel/fix")
        assertEquals(ChannelRoute("channel/fix", "s1", Destination.Attention), nav.top)
        // Attention lists sessions, so Esc focuses the session's card.
        assertTrue(nav.escape(returning))
        assertEquals(AttentionRoute, nav.top)
        assertEquals("s1", returning.row)
        // Unlisted, as before the computer's list arrives, it opens alone.
        nav.openSession("s2", place = null)
        assertEquals(ConversationRoute("s2", Destination.Attention), nav.top)
        nav.back()
        assertEquals(AttentionRoute, nav.top)
        assertEquals(Destination.Attention, nav.destination)
    }

    @Test
    fun theTabShowingIsMarkedWithoutTakingThePlaceOfAnAsk() {
        val nav = navigator()
        val returning = ReturnFocus()
        nav.select(Destination.Attention)
        nav.openChannel("channel/fix", tab = "s1")
        nav.showTab(Destination.Attention, "channel/fix", "s2")
        val shown = ChannelRoute("channel/fix", "s1", Destination.Attention, shown = "s2")
        assertEquals(shown, nav.top)
        assertEquals("s2", shown.marked)
        // Asking for the first tab again after swiping off it is a new ask,
        // and the list marks the tab asked for until the screen moves.
        nav.openChannel("channel/fix", tab = "s1")
        val asked = shown.copy(ask = 1, shown = null)
        assertEquals(asked, nav.top)
        assertEquals("s1", asked.marked)
        // A place no longer open is left alone.
        nav.showTab(Destination.Attention, "channel/gone", "s3")
        assertEquals(asked, nav.top)
        // Esc returns to the card that opened it, which Attention still lists.
        assertTrue(nav.escape(returning))
        assertEquals("s1", returning.row)
        // Work lists every session, so Esc returns to the tab showing.
        nav.select(Destination.Work)
        nav.openSession("s1", place = "channel/fix")
        nav.showTab(Destination.Work, "channel/fix", "s2")
        assertTrue(nav.escape(returning))
        assertEquals("s2", returning.row)
    }

    @Test
    fun aWorkItemReplacesAnotherAndAnAgentOnItOpensOverIt() {
        val nav = navigator()
        nav.select(Destination.Work)
        nav.openWork("a")
        nav.openWork("b")
        assertEquals(WorkItemRoute("b"), nav.top)
        assertEquals(2, nav.stacks.getValue(Destination.Work).size)
        nav.openChannel("channel/c", "s1")
        nav.back()
        assertEquals(WorkItemRoute("b"), nav.top)
    }

    @Test
    fun aConversationAndWhatItChangedLeadToEachOtherWithoutPilingUp() {
        val nav = navigator()
        nav.openChannel("channel/c", "s1")
        nav.openWork("a")
        assertEquals(WorkItemRoute("a", Destination.Projects), nav.top)
        nav.openChannel("channel/c", "s2")
        val channel = nav.top as ChannelRoute
        assertEquals("s2", channel.tab)
        assertEquals(2, nav.stacks.getValue(Destination.Projects).size)

        nav.openWork("a")
        val focus = ReturnFocus()
        assertTrue(nav.escape(focus))
        assertEquals("a", focus.row)
        assertEquals(channel, nav.top)
    }
}

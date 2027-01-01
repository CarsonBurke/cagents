package dev.cagents.mobile.android.ui

import androidx.compose.material.icons.Icons
import androidx.compose.material.icons.filled.Folder
import androidx.compose.material.icons.filled.Inbox
import androidx.compose.material.icons.filled.Settings
import androidx.compose.material.icons.filled.Work
import androidx.compose.material.icons.outlined.Folder
import androidx.compose.material.icons.outlined.Inbox
import androidx.compose.material.icons.outlined.Settings
import androidx.compose.material.icons.outlined.Work
import androidx.compose.runtime.Composable
import androidx.compose.runtime.MutableState
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.saveable.rememberSaveable
import androidx.compose.ui.graphics.vector.ImageVector
import androidx.navigation3.runtime.NavBackStack
import androidx.navigation3.runtime.NavKey
import androidx.navigation3.runtime.rememberNavBackStack
import dev.cagents.mobile.client.ChannelPlace
import kotlinx.coroutines.flow.MutableSharedFlow
import kotlinx.coroutines.flow.SharedFlow
import kotlinx.coroutines.flow.asSharedFlow
import kotlinx.serialization.Serializable

/** The app's four places, in the order the navigation bar lists them. */
enum class Destination(val label: String, val root: NavKey) {
    Projects("Projects", ProjectsRoute),
    Attention("Attention", AttentionRoute),
    Work("Work", WorkRoute),
    Settings("Settings", SettingsRoute),
}

/** [destination]'s icon in the navigation bar or rail, filled while it shows. */
fun destinationIcon(destination: Destination, selected: Boolean): ImageVector = when (destination) {
    Destination.Projects -> if (selected) Icons.Filled.Folder else Icons.Outlined.Folder
    Destination.Attention -> if (selected) Icons.Filled.Inbox else Icons.Outlined.Inbox
    Destination.Work -> if (selected) Icons.Filled.Work else Icons.Outlined.Work
    Destination.Settings -> if (selected) Icons.Filled.Settings else Icons.Outlined.Settings
}

@Serializable
data object ProjectsRoute : NavKey

/**
 * A screen of one [computer], by its ID: a session, project or branch of the
 * same ID on another computer is another one. Empty in a route saved before
 * routes said so, which is let go.
 */
sealed interface ComputerKey : NavKey {
    val computer: String
}

/** The conversations the computers' providers keep, opened from Projects. */
@Serializable
data object HistoryRoute : NavKey

/** What the computer's accounts have left, over whichever screen asked. */
@Serializable
data class UsageRoute(override val computer: String = "") : ComputerKey

/** What this phone keeps of one computer, opened from Settings. */
@Serializable
data class ComputerRoute(override val computer: String) : ComputerKey

/** How the phone reaches one computer. */
@Serializable
data class ConnectionRoute(override val computer: String) : ComputerKey

/** Setting a computer up by hand, rather than by its pairing code. */
@Serializable
data object HandSetupRoute : NavKey

@Serializable
data object AttentionRoute : NavKey

@Serializable
data object WorkRoute : NavKey

@Serializable
data object SettingsRoute : NavKey

/** The list or one library. Both are available before pairing a computer. */
@Serializable
data class LicensesRoute(val library: String? = null) : NavKey

/**
 * One conversation, opened from [from]'s list. Each list keeps its own
 * conversation beside it on a wide screen, so the same conversation can be
 * open from two places.
 */
@Serializable
data class ConversationRoute(
    override val computer: String = "",
    val session: String,
    val from: Destination = Destination.Projects,
) : ComputerKey

/**
 * A channel, or a session outside every channel, with its sessions as tabs,
 * opened from [from]'s list. [place] is a [dev.cagents.mobile.client.ChannelPlace]
 * key; [tab], when set, is the session to show, else the one most in need
 * of the person. Opening the same place on a tab again keeps the screen and
 * moves to that tab, even when it is [tab] still and the person has since
 * moved off it: [ask] counts those asks, so the screen tells a new one from
 * one it has already shown. [shown] is the tab the person last settled on,
 * which the list beside it marks; it isn't an ask, so one still waiting for
 * its tab to open keeps waiting.
 */
@Serializable
data class ChannelRoute(
    override val computer: String = "",
    val place: String,
    val tab: String? = null,
    val from: Destination = Destination.Projects,
    val ask: Int = 0,
    val shown: String? = null,
) : ComputerKey {
    /** The session whose row the list beside it marks. */
    val marked: String? get() = shown ?: tab
}

/**
 * One branch or pull request in progress, [item] of
 * [dev.cagents.mobile.protocol.Work.items], opened from [from]'s list or
 * from a conversation shown beside it.
 */
@Serializable
data class WorkItemRoute(
    override val computer: String = "",
    val item: String,
    val from: Destination = Destination.Work,
    /** Opened from a list, whose other items are a swipe away; see [AppViewModel.reading]. */
    val listed: Boolean = false,
) : ComputerKey {
    val place: WorkPlace get() = WorkPlace(computer, item)
}

/** One branch or pull request, by the computer it is read on. */
data class WorkPlace(val computer: String, val item: String)

/**
 * Pairing with a computer: scanning its code, or confirming one another app
 * opened, [offer] in [AppViewModel.takePairingLink]. The code itself isn't
 * part of the route, which is saved.
 */
@Serializable
data class PairingRoute(val offer: Long = 0) : NavKey

/**
 * Where the person is: a back stack for each [Destination], kept while they
 * visit the others, and which one is showing.
 *
 * Back goes back within the showing destination, then from another
 * destination's top to Projects, and from Projects' top out of the app, as
 * Material's navigation bar does.
 */
class Navigator(
    private val current: MutableState<Destination>,
    val stacks: Map<Destination, NavBackStack<NavKey>>,
) {
    val destination: Destination get() = current.value

    /** The keys on screen, bottom first: Projects' stack beneath the showing destination's. */
    val shown: List<Destination>
        get() = if (destination == Destination.Projects) listOf(Destination.Projects) else listOf(Destination.Projects, destination)

    val top: NavKey get() = stacks.getValue(destination).last()

    private val _topAsked = MutableSharedFlow<Destination>(extraBufferCapacity = 1)

    /** Each destination chosen while its list already showed alone, which is asked to scroll to its start. */
    val topAsked: SharedFlow<Destination> = _topAsked.asSharedFlow()

    /** Shows [destination]; choosing the one already showing goes back to its list, and from there to the list's start. */
    fun select(destination: Destination) {
        if (destination == current.value) {
            val stack = stacks.getValue(destination)
            if (stack.size == 1) _topAsked.tryEmit(destination)
            while (stack.size > 1) stack.removeAt(stack.lastIndex)
        }
        current.value = destination
    }

    /** Shows [destination] as it was left. */
    fun show(destination: Destination) {
        current.value = destination
    }

    fun push(key: NavKey) {
        val stack = stacks.getValue(destination)
        // Returning to Settings restores the reader. Jumping to a computer
        // from another tab or a pairing link must lead Back to its list.
        if (key is ComputerRoute || key is PairingRoute) stack.removeAll { it is LicensesRoute }
        stack.add(key)
    }

    /** Opens [session] on [computer] beside the showing list, in place of a conversation already open there. */
    fun openConversation(computer: String, session: String) {
        val stack = stacks.getValue(destination)
        val route = ConversationRoute(computer, session, destination)
        if (stack.last() == route) return
        if (stack.last() is ConversationRoute) stack.removeAt(stack.lastIndex)
        stack.add(route)
    }

    /**
     * Opens [place] on [computer] beside the showing list, on [tab] if given, in place of
     * whatever is open there. Already open, it moves to [tab], or stays on
     * the tab showing when none is asked for.
     */
    fun openChannel(computer: String, place: String, tab: String? = null) {
        val stack = stacks.getValue(destination)
        val top = stack.last()
        when {
            top is ChannelRoute && top.computer == computer && top.place == place && top.from == destination -> {
                if (tab != null) stack[stack.lastIndex] = top.copy(tab = tab, ask = top.ask + 1, shown = null)
            }
            top is ChannelRoute || top is ConversationRoute -> stack[stack.lastIndex] = ChannelRoute(computer, place, tab, destination)
            else -> {
                // From a work item's page, the conversation it was opened from is gone back to.
                val already = stack.indexOfFirst { it is ChannelRoute && it.computer == computer && it.place == place && it.from == destination }
                if (already < 0) {
                    stack.add(ChannelRoute(computer, place, tab, destination))
                } else {
                    while (stack.lastIndex > already) stack.removeAt(stack.lastIndex)
                    openChannel(computer, place, tab)
                }
            }
        }
    }

    /**
     * Opens the work [item] on [computer]: from the list, in place of another item; from a
     * conversation that made it, over it, so Back returns to the conversation. [listed], the
     * rest of the list is a swipe away.
     */
    fun openWork(computer: String, item: String, listed: Boolean = false) {
        val stack = stacks.getValue(destination)
        val route = WorkItemRoute(computer, item, destination, listed)
        if (stack.last() == route) return
        // Opened again from the conversation it leads to, it is gone back to.
        val already = stack.indexOfFirst { it is WorkItemRoute && it.place == route.place && (it.listed || !listed) }
        // The list has one page, which shows another of it: also from the chat of an agent on the last one.
        val page = if (listed) stack.indexOfFirst { it is WorkItemRoute && it.listed } else -1
        when {
            already >= 0 -> while (stack.lastIndex > already) stack.removeAt(stack.lastIndex)
            page >= 0 -> {
                while (stack.lastIndex > page) stack.removeAt(stack.lastIndex)
                stack[page] = route
            }
            stack.last() is WorkItemRoute -> stack[stack.lastIndex] = route
            else -> stack.add(route)
        }
    }

    /**
     * Opens [session] of [computer] on its own tab of [place], the place that shows it;
     * unlisted there, as before the computer has sent its list, the
     * conversation alone.
     */
    fun openSession(computer: String, session: String, place: String?) {
        if (place != null) openChannel(computer, place, session) else openConversation(computer, session)
    }

    /**
     * Notes that [place], opened from [from]'s list, now shows [session]'s
     * tab, so the list beside it selects that row and Back returns to it.
     * Not an ask: the screen is already there.
     */
    fun showTab(from: Destination, computer: String, place: String, session: String) {
        val stack = stacks.getValue(from)
        val index = stack.indexOfLast { it is ChannelRoute && it.computer == computer && it.place == place }
        val route = stack.getOrNull(index) as? ChannelRoute ?: return
        if (route.shown != session) stack[index] = route.copy(shown = session)
    }

    /** Notes that the page opened from [from]'s list now shows [place], swiped to. Not an ask, as [showTab]. */
    fun showWork(from: Destination, place: WorkPlace) {
        val stack = stacks.getValue(from)
        val index = stack.indexOfLast { it is WorkItemRoute && it.listed }
        val route = stack.getOrNull(index) as? WorkItemRoute ?: return
        if (route.place != place) stack[index] = route.copy(computer = place.computer, item = place.item)
    }

    fun back() {
        val stack = stacks.getValue(destination)
        when {
            stack.size > 1 -> stack.removeAt(stack.lastIndex)
            destination != Destination.Projects -> current.value = Destination.Projects
        }
    }

    /**
     * Whether a dialog about a computer's host key may show. Not
     * while pairing: the code carries the key the phone will trust, and the
     * pairing screen already says when it replaces another, so warning that
     * the old computer changed its identity would only alarm the person
     * doing what fixes it.
     */
    val showsHostKeyDialogs: Boolean get() = top !is PairingRoute

    /**
     * Esc as Back, short of leaving the app: closes the showing screen, and
     * says which list row to focus when that was a conversation or a channel. False when
     * there is nothing to close. Until the app is [setUp], only its setup
     * shows, so there is no other tab to go to.
     */
    fun escape(returnFocus: ReturnFocus, setUp: Boolean = true): Boolean {
        val stack = stacks.getValue(destination)
        val top = stack.last()
        when {
            stack.size > 1 -> {
                stack.removeAt(stack.lastIndex)
                returnFocus.computer = (top as? ComputerKey)?.computer
                when (top) {
                    is ConversationRoute -> returnFocus.row = top.session
                    is WorkItemRoute -> returnFocus.row = top.item
                    // Projects lists places; Attention some sessions, so the card that opened it.
                    is ChannelRoute -> returnFocus.row = when (top.from) {
                        Destination.Projects -> top.place
                        else -> top.tab ?: top.marked ?: top.place
                    }
                }
            }
            setUp && destination != Destination.Projects -> current.value = Destination.Projects
            else -> return false
        }
        return true
    }

    /** Session [from] on [computer] goes on as [to]: wherever it is open, [to] is now. */
    fun follow(computer: String, from: String, to: String) {
        for (stack in stacks.values) {
            stack.forEachIndexed { index, key ->
                if ((key as? ComputerKey)?.computer != computer) return@forEachIndexed
                val now = when (key) {
                    is ConversationRoute -> if (key.session == from) key.copy(session = to) else key
                    is ChannelRoute -> {
                        val moved = key.copy(
                            place = if (key.place == ChannelPlace.sessionKey(from)) ChannelPlace.sessionKey(to) else key.place,
                            tab = if (key.tab == from) to else key.tab,
                        )
                        // Asked for, as the screen may have settled on another tab while neither was listed.
                        if (key.shown == from) moved.copy(tab = to, ask = key.ask + 1, shown = null) else moved
                    }
                    else -> key
                }
                if (now != key) stack[index] = now
            }
        }
    }

    /** Nothing is left open of a computer that isn't in [all] any more. */
    fun keepTo(all: Set<String>) = removeAll { it is ComputerKey && it.computer !in all }

    /** Removes what [predicate] matches from every stack, keeping each destination's top. */
    fun removeAll(predicate: (NavKey) -> Boolean) {
        stacks.values.forEach { stack -> stack.removeAll { it != stack.first() && predicate(it) } }
    }
}

@Composable
fun rememberNavigator(start: Destination): Navigator {
    val current = rememberSaveable { mutableStateOf(start) }
    val stacks = Destination.entries.associateWith { rememberNavBackStack(it.root) }
    return remember(current, stacks.values.toList()) { Navigator(current, stacks) }
}

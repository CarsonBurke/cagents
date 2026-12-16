@file:OptIn(ExperimentalMaterial3Api::class)

package dev.cagents.mobile.android.ui

import androidx.compose.foundation.horizontalScroll
import androidx.compose.foundation.clickable
import androidx.compose.foundation.selection.selectable
import androidx.compose.foundation.selection.selectableGroup
import androidx.compose.material3.ListItem
import androidx.compose.material3.ListItemDefaults
import androidx.compose.material3.ModalBottomSheet
import androidx.compose.material3.rememberModalBottomSheetState
import kotlinx.coroutines.flow.combine
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.BoxWithConstraints
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.Spacer
import androidx.compose.foundation.layout.consumeWindowInsets
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.height
import androidx.compose.foundation.layout.navigationBarsPadding
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.size
import androidx.compose.foundation.layout.width
import androidx.compose.foundation.layout.widthIn
import androidx.compose.foundation.pager.HorizontalPager
import androidx.compose.foundation.pager.rememberPagerState
import androidx.compose.foundation.rememberScrollState
import androidx.compose.foundation.shape.RoundedCornerShape
import androidx.compose.foundation.text.selection.SelectionContainer
import androidx.compose.foundation.verticalScroll
import androidx.compose.material.icons.Icons
import androidx.compose.material.icons.automirrored.outlined.ArrowBack
import androidx.compose.material3.CircularProgressIndicator
import androidx.compose.material3.ExperimentalMaterial3Api
import androidx.compose.material3.Icon
import androidx.compose.material3.IconButton
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.Scaffold
import androidx.compose.material3.SnackbarHost
import androidx.compose.material3.SnackbarHostState
import androidx.compose.material3.Surface
import androidx.compose.material3.Text
import androidx.compose.material3.TextButton
import androidx.compose.material3.TopAppBar
import androidx.compose.material3.adaptive.currentWindowAdaptiveInfoV2
import androidx.compose.runtime.Composable
import androidx.compose.runtime.CompositionLocalProvider
import androidx.compose.runtime.DisposableEffect
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.SideEffect
import androidx.compose.runtime.getValue
import androidx.compose.runtime.key
import androidx.compose.runtime.mutableIntStateOf
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.rememberCoroutineScope
import androidx.compose.runtime.rememberUpdatedState
import androidx.compose.runtime.saveable.rememberSaveable
import androidx.compose.runtime.setValue
import androidx.compose.runtime.snapshotFlow
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.draw.alpha
import androidx.compose.ui.layout.onSizeChanged
import androidx.compose.ui.platform.LocalDensity
import androidx.compose.ui.semantics.LiveRegionMode
import androidx.compose.ui.semantics.Role
import androidx.compose.ui.semantics.heading
import androidx.compose.ui.semantics.liveRegion
import androidx.compose.ui.semantics.semantics
import androidx.compose.ui.text.TextStyle
import androidx.compose.ui.text.font.FontFamily
import androidx.compose.ui.text.rememberTextMeasurer
import androidx.compose.ui.text.style.TextAlign
import androidx.compose.ui.text.style.TextOverflow
import androidx.compose.ui.unit.Dp
import androidx.compose.ui.unit.dp
import androidx.compose.ui.unit.sp
import androidx.lifecycle.ViewModel
import androidx.lifecycle.ViewModelStore
import androidx.lifecycle.ViewModelStoreOwner
import androidx.lifecycle.compose.collectAsStateWithLifecycle
import androidx.lifecycle.viewmodel.compose.LocalViewModelStoreOwner
import androidx.lifecycle.viewmodel.compose.viewModel
import androidx.window.core.layout.WindowSizeClass
import dev.cagents.mobile.client.ChannelPlace
import dev.cagents.mobile.client.RowMark
import dev.cagents.mobile.client.RowState
import dev.cagents.mobile.client.TerminalView
import dev.cagents.mobile.client.computerName
import dev.cagents.mobile.client.pairAgainToStartWork
import dev.cagents.mobile.client.place
import dev.cagents.mobile.client.placeOf
import dev.cagents.mobile.protocol.Session
import dev.cagents.mobile.protocol.Surface as SessionSurface
import kotlinx.coroutines.flow.distinctUntilChanged
import kotlinx.coroutines.flow.map
import kotlinx.coroutines.launch

/**
 * A channel as the desktop shows it, its sessions as tabs in the computer's
 * order; or a session outside every channel, with the agents it started.
 * It opens on [ChannelRoute.tab], else the tab most in need of the person.
 * A chat tab is its conversation, with its decisions and composer; a
 * terminal agent's tab follows its screen, read-only. Swiping or choosing a
 * tab moves between them. When the computer lets the phone start work, a
 * channel's plus starts a new agent in it as a tab, as an empty channel's
 * New chat and New terminal agent do; an agent just started shows as
 * starting until the computer lists it, then opens on its tab.
 */
@Composable
fun ChannelScreen(
    vm: MainViewModel,
    route: ChannelRoute,
    snackbar: SnackbarHostState,
    /** Null while the list shows beside the channel, which needs no way back to it. */
    onBack: (() -> Unit)?,
    onSettings: () -> Unit,
    /** The person settled on a tab; the route keeps it, for the list's selection and Back. */
    onShown: (session: String) -> Unit,
    /** Opens the place on [session]'s tab, once it is open, as for an agent just started. */
    onOpenTab: (session: String) -> Unit,
) {
    val agents by vm.agents.collectAsStateWithLifecycle()
    val link by vm.link.collectAsStateWithLifecycle()
    val settings by vm.settings.collectAsStateWithLifecycle()
    val starting by vm.starting.collectAsStateWithLifecycle()
    val tree = agents?.tree
    val dismissed = agents?.dismissed.orEmpty()
    // An agent whose session has closed stands on its own: it opens there.
    val place = remember(tree, route.place, route.tab) {
        tree?.let { it.place(route.place) ?: route.tab?.let(it::placeOf)?.let(it::place) }
    }
    val computer = computerName(settings.name, link.host, settings.host).ifBlank { "your computer" }
    // A short window, as a phone on its side, keeps the chrome to a line each.
    val short = !currentWindowAdaptiveInfoV2().windowSizeClass.isHeightAtLeastBreakpoint(WindowSizeClass.HEIGHT_DP_MEDIUM_LOWER_BOUND)
    val frame = PlaceFrame(vm, link, computer, snackbar, onBack, onSettings, onShown, short)
    // A closed tab's conversation is no longer followed, even when it was the place's last.
    val stores = viewModel { TabStores() }
    val open = place?.tabs?.map { it.id }.orEmpty()
    LaunchedEffect(tree != null, open) { if (tree != null) stores.keepOnly(open.toSet()) }

    // An agent started here from the phone: starting until the computer lists it, then its tab opens.
    val channelId = route.place.removePrefix("channel/").takeIf { route.place.startsWith("channel/") }
    val pending = channelId?.let { starting[it] }
    val latestOpenTab by rememberUpdatedState(onOpenTab)
    LaunchedEffect(pending?.listed) { pending?.listed?.let { latestOpenTab(it) } }
    // Let go once its tab is open, not before, so the channel never looks empty in between.
    LaunchedEffect(pending, open) { if (pending?.listed != null && pending.listed in open) vm.startShown(pending.channel) }
    // A new agent starts only in a channel of a project the computer named.
    val channel = place?.channel
    val project = place?.project?.takeIf { link.startWork && link.projects.orEmpty().any { listed -> listed.id == it.id } }
    var newWork by rememberSaveable(route.place, stateSaver = NewWorkTarget.Saver) { mutableStateOf<NewWorkTarget?>(null) }
    val startHere: ((SessionSurface?) -> Unit)? = if (project != null && channel != null) {
        { kind -> newWork = NewWorkTarget.of(project.id, channel.id, kind) }
    } else {
        null
    }
    newWork?.let { target ->
        NewWorkSheet(
            vm,
            target,
            projectName = place?.project?.name?.ifBlank { null } ?: "Untitled project",
            channelTitle = place?.let(::placeTitle),
            channelWorktree = place?.channel?.worktree,
            computer = computerName(settings.name, link.host, settings.host),
            live = link.live,
            onStarted = {},
            onDismiss = { newWork = null },
        )
    }

    CompositionLocalProvider(LocalLive provides link.live) {
        when {
            place != null && place.tabs.isNotEmpty() -> key(place.key) {
                Tabs(frame, place, route, dismissed, stores, pending, onNewTab = startHere?.let { { it(null) } })
            }
            else -> PlaceScaffold(frame, place, route.place, chat = false, bannerHasData = link.loaded) { _ ->
                when {
                    tree == null -> Box(Modifier.fillMaxSize(), Alignment.Center) { CircularProgressIndicator() }
                    pending != null -> Starting(
                        pending,
                        computer,
                        Modifier.navigationBarsPadding().clearOfSides(),
                        action = startHere?.takeIf { pending.late }?.let { start -> { StartInChannel(start) } },
                    )
                    place == null -> EmptyState(
                        DesktopMark.Channel,
                        if (route.place.startsWith("channel/")) "This channel is closed" else "This session is closed",
                        "It's no longer open on $computer.",
                        Modifier.navigationBarsPadding().clearOfSides(),
                    )
                    else -> EmptyState(
                        DesktopMark.Channel,
                        "Nothing open in ${placeTitle(place)}",
                        when {
                            startHere != null -> "Start an agent here, or open one in this channel on $computer. Each shows here as a tab."
                            link.startWorkWithheld && place.channel != null ->
                                "Agents and terminals opened in this channel on $computer show here as tabs. ${pairAgainToStartWork(computer)}"
                            else -> "Agents and terminals opened in this channel on $computer show here as tabs."
                        },
                        Modifier.navigationBarsPadding().clearOfSides(),
                        action = startHere?.let { start -> { StartInChannel(start) } },
                    )
                }
            }
        }
    }
}

/** What every state of a channel's screen shares. */
private class PlaceFrame(
    val vm: MainViewModel,
    val link: Link,
    val computer: String,
    val snackbar: SnackbarHostState,
    val onBack: (() -> Unit)?,
    val onSettings: () -> Unit,
    val onShown: (session: String) -> Unit,
    /** The window is short: the bar leaves out its second line, and a tab's header its name. */
    val short: Boolean,
)

/**
 * The screen's frame: the [bar], by default one naming [place], and the
 * connection's banner, except over a conversation ([chat]), which says how
 * current it is itself. [content] gets how tall the bar and banner are.
 */
@Composable
private fun PlaceScaffold(
    frame: PlaceFrame,
    place: ChannelPlace?,
    key: String,
    chat: Boolean,
    bannerHasData: Boolean,
    bar: (@Composable () -> Unit)? = null,
    content: @Composable (chrome: () -> Dp) -> Unit,
) {
    val density = LocalDensity.current
    var chrome by remember { mutableStateOf(Dp.Unspecified) }
    Scaffold(
        // A conversation's tab shows the snackbar above its composer.
        snackbarHost = { if (!chat) SnackbarHost(frame.snackbar) },
        // Each tab keeps clear of the navigation bar, the keyboard and the
        // window's sides itself, so a composer's tint can reach the edge.
        contentWindowInsets = NoInsets,
        topBar = {
            Column(Modifier.onSizeChanged { chrome = with(density) { it.height.toDp() } }) {
                bar?.invoke() ?: TopAppBar(
                    navigationIcon = {
                        frame.onBack?.let { IconButton(onClick = it) { Icon(Icons.AutoMirrored.Outlined.ArrowBack, "Back") } }
                    },
                    title = { PlaceTitle(place, key, frame.short) },
                )
                if (!chat) {
                    ConnectionBanner(
                        connection = frame.link.connection,
                        hasData = bannerHasData,
                        live = frame.link.live,
                        lastHeard = frame.link.lastHeard,
                        computer = frame.computer,
                        onRetry = frame.vm::retryNow,
                        onSettings = frame.onSettings,
                        onReviewHostKey = frame.vm::reviewHostKey,
                    )
                }
            }
        },
    ) { padding ->
        Box(Modifier.fillMaxSize().padding(padding).consumeWindowInsets(padding)) { content { chrome } }
    }
}

/**
 * [place]'s sessions as tabs, opening on the one [route] asks for, else the
 * one most in need of the person. The tab showing is kept by session, so it
 * stays put as tabs come and go, and across rotation and the app being
 * ended in the background; a tab the route asks for again, as when its row
 * is tapped again, shows once more.
 */
@Composable
private fun Tabs(
    frame: PlaceFrame,
    place: ChannelPlace,
    route: ChannelRoute,
    dismissed: Set<String>,
    stores: TabStores,
    /** An agent started here that has no tab yet. */
    pending: PendingStart?,
    /** Opens the New tab sheet, when work can start here. */
    onNewTab: (() -> Unit)?,
) {
    val vm = frame.vm
    val tabs = place.tabs
    val latestTabs by rememberUpdatedState(tabs)
    fun indexOf(session: String?) = latestTabs.indexOfFirst { it.id == session }
    val asked = route.tab?.takeIf { indexOf(it) >= 0 }
    // The tab showing, set from the first composition so nothing else shows first.
    var current by rememberSaveable { mutableStateOf(asked ?: place.opening(dismissed)?.id ?: tabs.first().id) }
    // The route's ask already shown, so coming back to the screen doesn't show
    // it over the person's choice since. An ask for a tab not open yet, as
    // for a session just started, waits for the tab.
    var answered by rememberSaveable { mutableIntStateOf(if (asked != null) route.ask else route.ask - 1) }
    // Tabs once shown, whose conversations stay followed while the channel is open.
    var visited by rememberSaveable { mutableStateOf(listOf(current)) }
    val pager = rememberPagerState(initialPage = indexOf(current).coerceAtLeast(0)) { latestTabs.size }
    val scope = rememberCoroutineScope()

    LaunchedEffect(route.ask, asked) {
        if (route.ask != answered && asked != null) {
            answered = route.ask
            current = asked
        }
    }
    // Shows the current tab as tabs open and close, or another is asked for;
    // a gone one gives way to the tab now in its place.
    LaunchedEffect(current, tabs.map { it.id }) {
        val index = indexOf(current)
        when {
            index < 0 -> current = latestTabs[pager.currentPage.coerceAtMost(latestTabs.lastIndex)].id
            pager.currentPage != index && !pager.isScrollInProgress -> pager.scrollToPage(index)
        }
    }
    LaunchedEffect(pager) {
        var restored = true
        snapshotFlow { pager.settledPage }.collect { page ->
            // A pager restored after the tabs moved settles on another
            // session's page first: the current tab is scrolled to instead.
            val first = restored
            restored = false
            latestTabs.getOrNull(page)?.id?.takeIf { !first || it == current }?.let { session ->
                current = session
                frame.onShown(session)
                if (session !in visited) visited = visited + session
            }
        }
    }
    LaunchedEffect(tabs.map { it.id }) {
        val open = tabs.mapTo(HashSet()) { it.id }
        if (visited.any { it !in open }) visited = visited.filter { it in open }
    }

    // Chosen by session, not position, so a tab moving doesn't move the
    // selection; while swiping, the strip follows the page under the finger.
    val settled = tabs.firstOrNull { it.id == current }
    val sliding = latestTabs.getOrNull(pager.currentPage)?.id
    // The page a swipe last passed over: the frame a swipe settles on comes
    // before `current` catches up, and keeping to it stops the strip
    // twitching back to the tab it left.
    val slid = remember { arrayOfNulls<String>(1) }
    val selected = when {
        pager.isScrollInProgress -> sliding
        else -> slid[0]?.takeIf { it != current && it == latestTabs.getOrNull(pager.settledPage)?.id }
    } ?: current
    SideEffect { slid[0] = if (pager.isScrollInProgress) sliding else null }
    val terminal = remember(vm) { vm.remote.map { it.terminal } }.collectAsStateWithLifecycle(null).value
    // What the bar asks of the tab showing, such as opening its settings.
    val asks = remember { ChannelChrome() }
    var showingTabs by rememberSaveable { mutableStateOf(false) }
    val showing = tabs.firstOrNull { it.id == selected } ?: tabs.first()
    val showingView by remember(vm, showing.id) {
        combine(vm.remote, vm.settings) { remote, settings -> ConversationView.of(remote, settings, showing.id) }.distinctUntilChanged()
    }.collectAsStateWithLifecycle(remember(showing.id) { ConversationView.of(vm.remote.value, vm.settings.value, showing.id) })
    // The sheet has something to offer beyond the tab showing.
    val switchable = tabs.size > 1 || onNewTab != null || pending != null || place.channel != null
    if (showingTabs) {
        TabsSheet(
            place = place,
            selected = showing.id,
            dismissed = dismissed,
            pending = pending?.takeIf { !it.late && tabs.none(it::isOf) },
            onPick = { index ->
                showingTabs = false
                scope.launch { pager.animateScrollToPage(index) }
            },
            onNewTab = onNewTab?.let { start -> { showingTabs = false; start() } },
            onDismiss = { showingTabs = false },
        )
    }
    PlaceScaffold(
        frame, place, place.key,
        chat = settled?.let(::showsConversation) == true,
        bannerHasData = if (settled != null && showsTerminal(settled)) terminal?.session == settled.id && terminal.screen != null else frame.link.loaded,
        bar = {
            val note = worktreeNote(showing, place)
            val conversation = showingView.conversation?.takeIf { showsConversation(showing) && it.loaded }
            val failed = RowMark.stateOf(showing, dismissed) == RowState.Failed
            SessionBar(
                heading = if (conversation != null) {
                    SessionHeading.of(showingView, conversation.state, note, failed)
                } else {
                    SessionHeading.of(showing, note, kind = "Terminal".takeIf { showsTerminal(showing) }, failed = failed)
                },
                fallbackTitle = sessionTitle(showing),
                onBack = frame.onBack,
                live = if (conversation != null) showingView.live && !conversation.stale else frame.link.live,
                plan = conversation?.state?.plan.orEmpty(),
                onSettings = { asks.settingsFor = showing.id }.takeIf { conversation != null && showingView.settingsOpen },
                tabs = TabsBadge(
                    // A tab still starting counts, as the strip of tabs showed it.
                    count = tabs.size + (if (pending?.takeIf { !it.late && tabs.none(it::isOf) } != null) 1 else 0),
                    othersNeedYou = tabs.any { it.id != showing.id && RowMark.stateOf(it, dismissed).needsYou() },
                ),
                onTabs = { showingTabs = true }.takeIf { switchable },
                short = frame.short,
                place = place.channel?.let { placeTitle(place) },
            )
        },
    ) { chrome ->
        HorizontalPager(pager, Modifier.fillMaxSize(), key = { latestTabs[it].id }) { page ->
            val session = latestTabs[page]
            val shown = session.id == current
            when {
                showsConversation(session) -> if (session.id in visited || shown) {
                    CompositionLocalProvider(LocalViewModelStoreOwner provides remember(session.id) { stores.owner(session.id) }) {
                        ConversationScreen(
                            vm, session.id, frame.snackbar,
                            onBack = null,
                            onSettings = frame.onSettings,
                            inChannel = InChannel(above = chrome, shown = shown, chrome = asks),
                        )
                    }
                } else {
                    // Passed on the way to another tab: not followed for a glance.
                    Box(Modifier.fillMaxSize(), Alignment.Center) { CircularProgressIndicator() }
                }
                showsTerminal(session) -> Box(Modifier.fillMaxSize().clearOfSides()) {
                    TerminalPane(vm, session, following = shown)
                }
                else -> Box(Modifier.fillMaxSize().clearOfSides()) { Unavailable(session, frame.computer) }
            }
        }
    }
}

/**
 * A channel whose only agent was just started from the phone, until the
 * computer lists it; late, it says so rather than spinning on.
 */
@Composable
private fun Starting(pending: PendingStart, computer: String, modifier: Modifier = Modifier, action: (@Composable () -> Unit)? = null) {
    Column(
        modifier.fillMaxSize().padding(32.dp),
        verticalArrangement = Arrangement.Center,
        horizontalAlignment = Alignment.CenterHorizontally,
    ) {
        if (pending.late) {
            Icon(DesktopMark.Channel, null, Modifier.size(40.dp), tint = MaterialTheme.colorScheme.onSurfaceVariant)
        } else {
            CircularProgressIndicator(Modifier.size(32.dp))
        }
        Spacer(Modifier.height(16.dp))
        Column(
            Modifier.semantics(mergeDescendants = true) { liveRegion = LiveRegionMode.Polite },
            horizontalAlignment = Alignment.CenterHorizontally,
        ) {
            Text(
                if (pending.late) "${pending.label} hasn't shown up yet" else "Starting ${pending.label}…",
                style = MaterialTheme.typography.titleMedium,
                textAlign = TextAlign.Center,
                modifier = Modifier.semantics { heading() },
            )
            Spacer(Modifier.height(8.dp))
            Text(
                if (pending.late) {
                    "It was started from this phone, but $computer hasn't listed it yet. It opens here once it does."
                } else {
                    "It opens here as $computer starts it."
                },
                style = MaterialTheme.typography.bodyMedium,
                color = MaterialTheme.colorScheme.onSurfaceVariant,
                textAlign = TextAlign.Center,
                modifier = Modifier.widthIn(max = 420.dp),
            )
        }
        if (action != null) {
            Spacer(Modifier.height(24.dp))
            action()
        }
    }
}

/**
 * Each tab's own ViewModels, such as its conversation's watch: kept while
 * the channel is open, so going back to a tab is instant, and released as
 * its tab closes or the channel does.
 */
internal class TabStores : ViewModel() {
    private val stores = HashMap<String, ViewModelStore>()

    fun owner(session: String): ViewModelStoreOwner {
        val store = stores.getOrPut(session) { ViewModelStore() }
        return object : ViewModelStoreOwner {
            override val viewModelStore: ViewModelStore = store
        }
    }

    /** Releases the tabs no longer among [open]. */
    fun keepOnly(open: Set<String>) {
        val closed = stores.keys - open
        closed.forEach { stores.remove(it)?.clear() }
    }

    override fun onCleared() {
        stores.values.forEach(ViewModelStore::clear)
        stores.clear()
    }
}

/**
 * Where [session] works when that isn't where its place does: another
 * worktree, or the main checkout in a channel on a worktree.
 */
private fun worktreeNote(session: Session, place: ChannelPlace): String? {
    val base = place.channel?.worktree ?: place.tabs.first().worktree.takeIf { place.channel == null }
    return when (val own = session.worktree) {
        base -> null
        null -> "main checkout".takeIf { session.projectId != null }
        else -> own
    }
}

/** Whether [session]'s tab follows its terminal's screen. */
internal fun showsTerminal(session: Session): Boolean = session.surface == SessionSurface.Terminal && session.terminalWatchable

/** Whether [session]'s tab is its conversation. */
internal fun showsConversation(session: Session): Boolean = session.surface != SessionSurface.Terminal && session.watchable

/** Whether [session] has a tab the phone can show: its conversation, or its terminal's screen. */
internal fun opensOnPhone(session: Session): Boolean = showsConversation(session) || showsTerminal(session)

/** What opening a session's row does, for accessibility: where it opens. */
internal fun openLabel(channel: String?): String = channel?.let { "Open in $it" } ?: "Open"

/** What a place is called: its channel's title, or its session's. */
private fun placeTitle(place: ChannelPlace): String =
    place.channel?.let { it.title.ifBlank { "New channel" } } ?: place.tabs.firstOrNull()?.let(::sessionTitle) ?: "Session"

/** The bar's title: the place's name, and beneath it its project and worktree. */
@Composable
private fun PlaceTitle(place: ChannelPlace?, key: String, short: Boolean) {
    Column {
        Text(
            place?.let(::placeTitle) ?: if (key.startsWith("channel/")) "Channel" else "Session",
            maxLines = 1,
            overflow = TextOverflow.Ellipsis,
        )
        if (place != null && !short) {
            val worktree = place.channel?.worktree ?: place.tabs.firstOrNull()?.worktree
            Row(verticalAlignment = Alignment.CenterVertically, horizontalArrangement = Arrangement.spacedBy(6.dp)) {
                Text(
                    place.project?.name?.ifBlank { null } ?: "Outside projects",
                    style = MaterialTheme.typography.labelMedium,
                    color = MaterialTheme.colorScheme.onSurfaceVariant,
                    maxLines = 1,
                    overflow = TextOverflow.Ellipsis,
                    modifier = Modifier.weight(1f, fill = false),
                )
                worktree?.let { WorktreeChip(it) }
            }
        }
    }
}

/** Whether a tab in [this] state waits on the person, as one asking or failed does. */
private fun dev.cagents.mobile.client.RowState?.needsYou(): Boolean = this != null && this != dev.cagents.mobile.client.RowState.Working

/**
 * The channel's tabs, as the desktop's strip has them, behind the bar's
 * title: what each is and is doing, the one showing marked, an agent still
 * starting, and New tab where work can start here.
 */
@Composable
private fun TabsSheet(
    place: ChannelPlace,
    selected: String,
    dismissed: Set<String>,
    pending: PendingStart?,
    onPick: (index: Int) -> Unit,
    onNewTab: (() -> Unit)?,
    onDismiss: () -> Unit,
) {
    ModalBottomSheet(onDismissRequest = onDismiss, sheetState = rememberModalBottomSheetState(skipPartiallyExpanded = true)) {
        Column(Modifier.verticalScroll(rememberScrollState()).navigationBarsPadding().padding(bottom = 8.dp)) {
            Box(Modifier.padding(start = 24.dp, end = 24.dp, bottom = 8.dp)) { PlaceTitle(place, place.key, short = false) }
            Column(Modifier.selectableGroup()) {
                place.tabs.forEachIndexed { index, session ->
                    val state = RowMark.stateOf(session, dismissed)
                    val current = session.id == selected
                    ListItem(
                        leadingContent = {
                            Box(Modifier.size(24.dp), Alignment.Center) {
                                when {
                                    hasProviderMark(session.provider) -> ProviderMark(session.provider, 20.dp, description = session.providerLabel ?: session.provider)
                                    else -> Icon(
                                        if (session.provider.isNullOrBlank()) DesktopMark.Terminal else DesktopMark.Agent,
                                        null,
                                        Modifier.size(20.dp),
                                    )
                                }
                            }
                        },
                        headlineContent = { Text(sessionTitle(session), maxLines = 2, overflow = TextOverflow.Ellipsis) },
                        supportingContent = {
                            Text(
                                listOfNotNull(
                                    stateText(session),
                                    "Terminal".takeIf { session.surface == SessionSurface.Terminal },
                                    worktreeNote(session, place),
                                ).joinToString(" · "),
                                maxLines = 1,
                                overflow = TextOverflow.Ellipsis,
                            )
                        },
                        trailingContent = state?.let { { RowStateMark(it) } },
                        colors = if (current) {
                            ListItemDefaults.colors(containerColor = MaterialTheme.colorScheme.secondaryContainer)
                        } else {
                            ListItemDefaults.colors()
                        },
                        modifier = Modifier
                            .alpha(if (session.exited) 0.6f else 1f)
                            .selectable(selected = current, role = Role.Tab) { onPick(index) },
                    )
                }
            }
            pending?.let {
                ListItem(
                    leadingContent = { Box(Modifier.size(24.dp), Alignment.Center) { CircularProgressIndicator(Modifier.size(18.dp), strokeWidth = 2.dp) } },
                    headlineContent = { Text("Starting ${it.label}…") },
                )
            }
            onNewTab?.let { start ->
                ListItem(
                    leadingContent = { Box(Modifier.size(24.dp), Alignment.Center) { Icon(DesktopMark.Plus, null, Modifier.size(20.dp)) } },
                    headlineContent = { Text("New tab") },
                    modifier = Modifier.clickable(role = Role.Button, onClick = start),
                )
            }
        }
    }
}

/**
 * A terminal agent's tab: its screen as the computer last sent it, in a
 * fixed-width font fitted to the width where it can be read, else scrolling
 * sideways. Followed while it is the tab showing; the phone can't type into
 * it.
 */
@Composable
private fun TerminalPane(vm: MainViewModel, session: Session, following: Boolean) {
    DisposableEffect(session.id, following) {
        if (following) vm.watchTerminal(session.id)
        onDispose { if (following) vm.unwatchTerminal(session.id) }
    }
    LaunchedEffect(session.id, following) { if (following) vm.sawSession(session.id) }
    val view: TerminalView? by remember(vm, session.id) {
        vm.remote.map { remote -> remote.terminal?.takeIf { it.session == session.id } }.distinctUntilChanged()
    }.collectAsStateWithLifecycle(null)
    val live = LocalLive.current
    val now = rememberNow()
    val screen = view?.screen
    Column(Modifier.fillMaxSize().navigationBarsPadding()) {
        view?.ended?.let { message ->
            Surface(
                color = MaterialTheme.colorScheme.secondaryContainer,
                contentColor = MaterialTheme.colorScheme.onSecondaryContainer,
                shape = RoundedCornerShape(12.dp),
                modifier = Modifier.fillMaxWidth().padding(horizontal = 12.dp, vertical = 6.dp),
            ) {
                Row(Modifier.padding(start = 14.dp, end = 4.dp, top = 4.dp, bottom = 4.dp), verticalAlignment = Alignment.CenterVertically) {
                    Text(message, style = MaterialTheme.typography.bodyMedium, modifier = Modifier.weight(1f).padding(vertical = 8.dp))
                    if (!session.exited) TextButton(onClick = { vm.watchTerminal(session.id) }) { Text("Try again") }
                }
            }
        }
        Surface(
            color = MaterialTheme.colorScheme.surfaceContainer,
            contentColor = MaterialTheme.colorScheme.onSurface,
            modifier = Modifier.weight(1f).fillMaxWidth(),
        ) {
            when {
                screen != null -> TerminalText(screen.lines, screen.columns, Modifier.alpha(if (live && view?.ended == null) 1f else 0.6f))
                view?.ended == null && live -> Box(Modifier.fillMaxSize(), Alignment.Center) { CircularProgressIndicator() }
            }
        }
        Text(
            listOfNotNull(
                if (screen?.clipped == true) "Read-only, and only part of the screen fits." else "Read-only.",
                screen?.lastOutputAt?.let { relativeAge(it, now) }?.let { if (it == "now") "Output just now." else "Last output $it ago." },
                "Answer it in its terminal on the computer.",
            ).joinToString(" "),
            style = MaterialTheme.typography.bodySmall,
            color = MaterialTheme.colorScheme.onSurfaceVariant,
            modifier = Modifier.padding(horizontal = 16.dp, vertical = 12.dp),
        )
    }
}

/**
 * A terminal's [lines], [columns] wide, newest at the bottom: in a font
 * small enough for all of them to fit the width, down to the smallest that
 * still reads, past which it scrolls sideways.
 */
@Composable
private fun TerminalText(lines: List<String>, columns: Int, modifier: Modifier = Modifier) {
    val measurer = rememberTextMeasurer()
    val base = remember { TextStyle(fontFamily = FontFamily.Monospace, fontSize = TERMINAL_LARGEST) }
    // How wide one cell is at the largest size, which the others scale from.
    val cell = remember(measurer) { measurer.measure("0".repeat(64), base).size.width / 64f }
    BoxWithConstraints(modifier.fillMaxSize().padding(horizontal = 8.dp, vertical = 8.dp)) {
        val width = constraints.maxWidth.toFloat()
        val fit = TERMINAL_LARGEST.value * width / (cell * columns.coerceAtLeast(1))
        val size = fit.coerceIn(TERMINAL_SMALLEST.value, TERMINAL_LARGEST.value).sp
        SelectionContainer {
            Text(
                lines.joinToString("\n"),
                style = base.copy(fontSize = size, lineHeight = size * 1.25f),
                softWrap = false,
                modifier = Modifier
                    .fillMaxSize()
                    // Scrolled to the bottom, where the newest rows are, from the start.
                    .verticalScroll(rememberScrollState(), reverseScrolling = true)
                    .horizontalScroll(rememberScrollState()),
            )
        }
    }
}

/** The largest and smallest a terminal's text is set, to fit its width. */
private val TERMINAL_LARGEST = 12.sp
private val TERMINAL_SMALLEST = 8.sp

/** A tab the phone can't show, saying why and where it can be used. */
@Composable
private fun Unavailable(session: Session, computer: String) {
    val terminal = session.surface == SessionSurface.Terminal
    when {
        session.exited -> EmptyState(DesktopMark.Agent, sessionTitle(session), "It has ended.")
        terminal && session.provider.isNullOrBlank() -> EmptyState(
            DesktopMark.Terminal,
            sessionTitle(session),
            "A terminal. Use it on $computer: the phone shows only agents' terminals.",
        )
        else -> EmptyState(
            if (terminal) DesktopMark.Terminal else DesktopMark.Agent,
            sessionTitle(session),
            "The phone can't show this one. Open it on $computer.",
        )
    }
}

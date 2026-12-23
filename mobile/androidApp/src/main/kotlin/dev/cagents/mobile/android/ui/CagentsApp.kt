package dev.cagents.mobile.android.ui

import androidx.compose.material3.Badge
import androidx.compose.material3.BadgedBox
import androidx.compose.material3.Icon
import androidx.compose.material3.SnackbarHostState
import androidx.compose.material3.Text
import androidx.compose.material3.adaptive.ExperimentalMaterial3AdaptiveApi
import androidx.compose.material3.adaptive.currentWindowAdaptiveInfoV2
import androidx.compose.material3.adaptive.layout.ListDetailPaneScaffoldRole
import androidx.compose.material3.adaptive.layout.PaneAdaptedValue
import androidx.compose.material3.adaptive.navigation3.ListDetailSceneStrategy
import androidx.compose.material3.adaptive.navigation3.LocalListDetailSceneScope
import androidx.compose.material3.adaptive.navigation3.rememberListDetailSceneStrategy
import androidx.compose.material3.adaptive.navigationsuite.NavigationSuiteScaffold
import androidx.compose.material3.adaptive.navigationsuite.NavigationSuiteScaffoldDefaults
import androidx.compose.material3.adaptive.navigationsuite.NavigationSuiteType
import androidx.compose.runtime.Composable
import androidx.compose.runtime.CompositionLocalProvider
import androidx.compose.runtime.DisposableEffect
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.saveable.rememberSaveable
import androidx.compose.runtime.setValue
import androidx.compose.runtime.remember
import androidx.compose.ui.Modifier
import androidx.compose.ui.semantics.contentDescription
import androidx.compose.ui.semantics.semantics
import androidx.compose.ui.text.style.TextOverflow
import androidx.lifecycle.compose.collectAsStateWithLifecycle
import androidx.lifecycle.viewmodel.compose.viewModel
import androidx.lifecycle.viewmodel.navigation3.rememberViewModelStoreNavEntryDecorator
import androidx.navigation3.runtime.NavEntry
import androidx.navigation3.runtime.NavKey
import androidx.navigation3.runtime.entryProvider
import androidx.navigation3.runtime.rememberDecoratedNavEntries
import androidx.navigation3.runtime.rememberSaveableStateHolderNavEntryDecorator
import androidx.navigation3.ui.NavDisplay
import dev.cagents.mobile.android.lock.AppLock
import dev.cagents.mobile.android.lock.LockGate
import dev.cagents.mobile.client.placeOf
import kotlinx.coroutines.flow.collectLatest
import kotlinx.coroutines.flow.filterNotNull
import kotlinx.coroutines.flow.first
import kotlinx.coroutines.withTimeoutOrNull
import kotlin.time.Duration.Companion.seconds

@OptIn(ExperimentalMaterial3AdaptiveApi::class)
@Composable
fun CagentsApp(lock: AppLock, vm: MainViewModel = viewModel(), escape: EscapeKey = remember { EscapeKey() }) {
    val settings by vm.settings.collectAsStateWithLifecycle()
    val navigator = rememberNavigator(if (settings.isComplete) Destination.Projects else Destination.Settings)
    val snackbar = remember { SnackbarHostState() }
    val inbox by vm.inbox.collectAsStateWithLifecycle()
    val attentionUnseen by vm.attentionUnseen.collectAsStateWithLifecycle()

    LaunchedEffect(vm) {
        // A new message replaces the one showing rather than queueing behind it.
        vm.messages.collectLatest { snackbar.showSnackbar(it) }
    }

    // A chat that moves to another account goes on under another id: stay with it.
    LaunchedEffect(vm, navigator) {
        vm.moved.collect { moved -> moved.forEach { (from, to) -> navigator.follow(from, to) } }
    }

    val pairingOffer by vm.pairingOffer.collectAsStateWithLifecycle()
    LaunchedEffect(pairingOffer) {
        val offer = pairingOffer ?: return@LaunchedEffect
        if (navigator.top == PairingRoute(offer)) return@LaunchedEffect
        // One pairing at a time: a newer link replaces a pairing screen already open.
        navigator.removeAll { it is PairingRoute }
        navigator.select(Destination.Settings)
        navigator.push(PairingRoute(offer))
    }

    // A session the app's own notification asked for: its channel, on its
    // tab, beside the list showing, so Back returns there. Settings has no
    // list to show it beside, so it opens from Projects.
    val requested by vm.requestedConversation.collectAsStateWithLifecycle()
    LaunchedEffect(requested) {
        val session = requested ?: return@LaunchedEffect
        if (settings.isComplete) {
            // Opened from the notification, the app waits a moment for the
            // computer's list to name the session, unless the computer changes.
            val computer = vm.settings.value.computer
            val changes = vm.remote.value.computerChanges
            val named = withTimeoutOrNull(PLACE_WAIT) {
                vm.agents.filterNotNull().first { it.computerChanges > changes || (it.computerChanges == changes && it.tree.placeOf(session) != null) }
            }
            val agents = named ?: vm.agents.value
            // A notification from the computer the app has since left isn't opened against another.
            val left = vm.settings.value.computer != computer || vm.remote.value.computerChanges != changes ||
                (agents != null && agents.computerChanges > changes)
            if (!left) {
                if (navigator.destination == Destination.Settings) navigator.select(Destination.Projects)
                navigator.openSession(session, agents?.tree?.placeOf(session))
            }
        }
        vm.conversationOpened(session)
    }


    // Conversations and channels open beside the lists belong to the
    // computer they came from; once it changes, by hand or by pairing, they go.
    var computer by rememberSaveable { mutableStateOf(settings.computer) }
    LaunchedEffect(settings.computer) {
        if (settings.computer != computer) {
            navigator.removeAll { it is ConversationRoute || it is ChannelRoute || it is WorkItemRoute || it is HistoryRoute || it is UsageRoute }
            computer = settings.computer
        }
    }

    val adaptive = currentWindowAdaptiveInfoV2()
    val suite = NavigationSuiteScaffoldDefaults.calculateFromAdaptiveInfo(adaptive)
    val top = navigator.top
    // Setting up and pairing take the whole screen. On a phone so does a
    // conversation or a channel, whose composer sits where the bar would,
    // and what an agent changed, which is read at length.
    val layout = when {
        !settings.isComplete || top is PairingRoute -> NavigationSuiteType.None
        (top is ConversationRoute || top is ChannelRoute || top is WorkItemRoute || top is HistoryRoute || top is UsageRoute) && suite == NavigationSuiteType.NavigationBar -> NavigationSuiteType.None
        else -> suite
    }

    // Asked to search from beside or over Projects, whose field finds everything.
    var searchAsked by remember { mutableStateOf(false) }

    val openUsage: () -> Unit = { if (navigator.top != UsageRoute) navigator.push(UsageRoute) }
    val listDetail = rememberListDetailSceneStrategy<NavKey>()
    val provider = entryProvider {
        entry<ProjectsRoute>(
            metadata = ListDetailSceneStrategy.listPane(Destination.Projects) { ChoosePlaceholder("Choose a channel, chat or terminal to open it here.") },
        ) {
            PaneSides(ListDetailPaneScaffoldRole.List) {
                ProjectsScreen(
                    vm = vm,
                    snackbar = snackbar,
                    selected = (navigator.stacks.getValue(Destination.Projects).last() as? ChannelRoute)?.place,
                    onOpen = navigator::openChannel,
                    onOpenSession = { session -> navigator.openSession(session, vm.agents.value?.tree?.placeOf(session)) },
                    searchAsked = searchAsked,
                    onSearching = { searchAsked = false },
                    onHistory = { if (navigator.top != HistoryRoute) navigator.push(HistoryRoute) },
                    onSettings = { navigator.select(Destination.Settings) },
                )
            }
        }
        entry<AttentionRoute>(
            metadata = ListDetailSceneStrategy.listPane(Destination.Attention) { ChoosePlaceholder("Choose one to answer or read it here.") },
        ) {
            PaneSides(ListDetailPaneScaffoldRole.List) {
                AttentionScreen(
                    vm = vm,
                    snackbar = snackbar,
                    selected = navigator.stacks.getValue(Destination.Attention).last().let { (it as? ChannelRoute)?.marked ?: (it as? ConversationRoute)?.session },
                    onOpen = { session -> navigator.openSession(session, vm.agents.value?.tree?.placeOf(session)) },
                    onOpenChannel = navigator::openChannel,
                    onSettings = { navigator.select(Destination.Settings) },
                )
            }
        }
        entry<WorkRoute>(
            metadata = ListDetailSceneStrategy.listPane(Destination.Work) { ChoosePlaceholder("Choose a branch or pull request to read it here.") },
        ) {
            PaneSides(ListDetailPaneScaffoldRole.List) {
                WorkScreen(
                    vm = vm,
                    snackbar = snackbar,
                    selected = navigator.stacks.getValue(Destination.Work).let { stack ->
                        // An agent opened from an item's page leaves the item marked.
                        stack.asReversed().firstNotNullOfOrNull { (it as? WorkItemRoute)?.item }
                            ?: stack.last().let { (it as? ChannelRoute)?.marked ?: (it as? ConversationRoute)?.session }
                    },
                    onOpenWork = navigator::openWork,
                    onOpen = { session -> navigator.openSession(session, vm.agents.value?.tree?.placeOf(session)) },
                    onSettings = { navigator.select(Destination.Settings) },
                )
            }
        }
        entry<HistoryRoute>(metadata = ListDetailSceneStrategy.detailPane(Destination.Projects)) {
            val besideList = LocalListDetailSceneScope.current
                ?.scaffoldTransitionScope?.scaffoldStateTransition?.targetState
                ?.get(ListDetailPaneScaffoldRole.List) == PaneAdaptedValue.Expanded
            PaneSides(ListDetailPaneScaffoldRole.Detail) {
                HistoryScreen(
                    vm = vm,
                    snackbar = snackbar,
                    onBack = if (besideList) null else navigator::back,
                    onOpen = { session -> navigator.openSession(session, vm.agents.value?.tree?.placeOf(session)) },
                    onSearch = {
                        if (!besideList) navigator.back()
                        searchAsked = true
                    },
                    onSettings = { navigator.select(Destination.Settings) },
                )
            }
        }
        entry<ConversationRoute>(
            clazzContentKey = { "conversation/${it.from}/${it.session}" },
            metadata = { ListDetailSceneStrategy.detailPane(it.from) },
        ) { route ->
            // Beside its list, as on a tablet, the conversation needs no way
            // back to it: the list is right there, and system back still closes it.
            val besideList = LocalListDetailSceneScope.current
                ?.scaffoldTransitionScope?.scaffoldStateTransition?.targetState
                ?.get(ListDetailPaneScaffoldRole.List) == PaneAdaptedValue.Expanded
            PaneSides(ListDetailPaneScaffoldRole.Detail) {
                ConversationScreen(
                    vm = vm,
                    session = route.session,
                    snackbar = snackbar,
                    onBack = if (besideList) null else navigator::back,
                    onSettings = { navigator.select(Destination.Settings) },
                    onUsage = openUsage,
                )
            }
        }
        entry<ChannelRoute>(
            // The same screen on another tab, as when asked for one, keeps its state.
            clazzContentKey = { "channel/${it.from}/${it.place}" },
            metadata = { ListDetailSceneStrategy.detailPane(it.from) },
        ) { route ->
            val besideList = LocalListDetailSceneScope.current
                ?.scaffoldTransitionScope?.scaffoldStateTransition?.targetState
                ?.get(ListDetailPaneScaffoldRole.List) == PaneAdaptedValue.Expanded
            PaneSides(ListDetailPaneScaffoldRole.Detail) {
                ChannelScreen(
                    vm = vm,
                    route = route,
                    snackbar = snackbar,
                    onBack = if (besideList) null else navigator::back,
                    onSettings = { navigator.select(Destination.Settings) },
                    onUsage = openUsage,
                    onShown = { navigator.showTab(route.from, route.place, it) },
                    onOpenWork = navigator::openWork,
                    onOpenTab = { navigator.openChannel(route.place, it) },
                )
            }
        }
        entry<WorkItemRoute>(
            clazzContentKey = { "work/${it.from}/${it.item}" },
            metadata = { ListDetailSceneStrategy.detailPane(it.from) },
        ) { route ->
            val besideList = LocalListDetailSceneScope.current
                ?.scaffoldTransitionScope?.scaffoldStateTransition?.targetState
                ?.get(ListDetailPaneScaffoldRole.List) == PaneAdaptedValue.Expanded
            // Opened over a conversation, it needs a way back to it even beside the list.
            val overAnother = navigator.stacks.getValue(route.from).indexOf(route) > 1
            PaneSides(ListDetailPaneScaffoldRole.Detail) {
                WorkItemScreen(
                    vm = vm,
                    id = route.item,
                    snackbar = snackbar,
                    onBack = if (besideList && !overAnother) null else navigator::back,
                    onOpenSession = { session -> navigator.openSession(session, vm.agents.value?.tree?.placeOf(session)) },
                    onSettings = { navigator.select(Destination.Settings) },
                )
            }
        }
        entry<SettingsRoute> {
            SettingsScreen(
                vm = vm,
                lock = lock,
                snackbar = snackbar,
                canGoBack = false,
                onBack = navigator::back,
                onScan = { navigator.push(PairingRoute()) },
                onUsage = openUsage,
                onConnected = { firstRun ->
                    // From first-run setup, saving leads on to the projects.
                    if (firstRun) navigator.select(Destination.Projects)
                },
            )
        }
        entry<UsageRoute> {
            UsageScreen(
                vm = vm,
                snackbar = snackbar,
                onBack = navigator::back,
                onSettings = { navigator.select(Destination.Settings) },
            )
        }
        entry<PairingRoute> { route ->
            PairingScreen(
                link = { if (route.offer == 0L) null else vm.takePairingLink(route.offer) },
                onBack = navigator::back,
                onPaired = {
                    // Paired: on to the new computer's projects, with nothing to go back to.
                    navigator.removeAll { it is PairingRoute }
                    navigator.select(Destination.Projects)
                    vm.showManualSetup(false)
                },
                onManual = {
                    vm.showManualSetup()
                    navigator.back()
                },
            )
        }
    }
    // Each destination keeps its screens' saved state and ViewModels while
    // another shows, until they leave its stack.
    val entries: Map<Destination, List<NavEntry<NavKey>>> = navigator.stacks.mapValues { (_, stack) ->
        rememberDecoratedNavEntries(
            backStack = stack,
            entryDecorators = listOf(
                rememberSaveableStateHolderNavEntryDecorator(),
                rememberViewModelStoreNavEntryDecorator(),
            ),
            entryProvider = provider,
        )
    }

    // A link that opened the app, such as a pairing code, waits on the back
    // stacks behind the lock; the entries above keep each screen's state
    // while the lock hides it.
    val returnFocus = remember { ReturnFocus() }
    ForgetUnclaimedReturnFocus(returnFocus)
    LockGate(lock) {
        DisposableEffect(escape, navigator) {
            escape.handler = { navigator.escape(returnFocus, setUp = vm.settings.value.isComplete) }
            onDispose { escape.handler = null }
        }
        if (navigator.showsHostKeyDialogs) {
            HostKeyDialogs(vm, onPairAgain = {
                navigator.select(Destination.Settings)
                if (navigator.top !is PairingRoute) navigator.push(PairingRoute())
            })
        }
        if (settings.isComplete && top !is PairingRoute) {
            UnsentMessageDialog(vm, onOpen = { session -> navigator.openSession(session, vm.agents.value?.tree?.placeOf(session)) })
        }
        NavigationSuiteScaffold(
            layoutType = layout,
            navigationSuiteItems = {
                Destination.entries.forEach { destination ->
                    val selected = navigator.destination == destination
                    item(
                        selected = selected,
                        onClick = { navigator.select(destination) },
                        icon = {
                            if (destination == Destination.Attention && attentionUnseen) {
                                BadgedBox(badge = {
                                    if (inbox.count > 0) Badge { Text(if (inbox.count > 99) "99+" else inbox.count.toString()) } else Badge()
                                }) {
                                    Icon(destinationIcon(destination, selected), contentDescription = null)
                                }
                            } else {
                                Icon(destinationIcon(destination, selected), contentDescription = null)
                            }
                        },
                        label = { Text(destination.label, maxLines = 1, overflow = TextOverflow.Ellipsis) },
                        modifier = if (destination == Destination.Attention) {
                            Modifier.semantics { contentDescription = attentionDescription(inbox.count, attentionUnseen) }
                        } else {
                            Modifier
                        },
                    )
                }
            },
        ) {
            // Until a computer is set up there is nowhere else to go, so back
            // from setup leaves the app.
            val shown = if (settings.isComplete) navigator.shown else listOf(Destination.Settings)
            CompositionLocalProvider(LocalReturnFocus provides returnFocus) {
                NavDisplay(
                    entries = shown.flatMap { entries.getValue(it) },
                    sceneStrategies = listOf(listDetail),
                    onBack = navigator::back,
                )
            }
        }
    }
}

private fun attentionDescription(count: Int, unseen: Boolean): String = when {
    count == 1 -> "Attention, 1 needs you"
    count > 1 -> "Attention, $count need you"
    unseen -> "Attention, new updates"
    else -> "Attention"
}

/** How long a session a notification opens waits for the computer's list to find its channel. */
private val PLACE_WAIT = 10.seconds

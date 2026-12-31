package dev.cagents.mobile.android.ui

import androidx.compose.material3.Badge
import androidx.compose.material3.BadgedBox
import androidx.compose.material3.Icon
import androidx.compose.material3.SnackbarDuration
import androidx.compose.material3.SnackbarHostState
import androidx.compose.material3.SnackbarResult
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
import androidx.compose.runtime.key
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.rememberUpdatedState
import androidx.compose.runtime.saveable.rememberSaveable
import androidx.compose.runtime.setValue
import androidx.compose.ui.Modifier
import androidx.compose.ui.platform.LocalUriHandler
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
import kotlin.time.Duration.Companion.seconds
import kotlinx.coroutines.flow.collectLatest
import kotlinx.coroutines.flow.filterNotNull
import kotlinx.coroutines.flow.first
import kotlinx.coroutines.withTimeoutOrNull

/**
 * The app: its destinations, each with what is open from it. Every one shows
 * all of the person's computers together, so whatever opens names its computer.
 */
@OptIn(ExperimentalMaterial3AdaptiveApi::class)
@Composable
fun CagentsApp(lock: AppLock, app: AppViewModel = viewModel(), escape: EscapeKey = remember { EscapeKey() }) {
    val computers by app.computers.collectAsStateWithLifecycle()
    val current by app.current.collectAsStateWithLifecycle()
    val setUp = current != null
    val navigator = rememberNavigator(if (setUp) Destination.Projects else Destination.Settings)
    val snackbar = remember { SnackbarHostState() }
    val attention by app.attention.collectAsStateWithLifecycle()
    val repeated by app.repeated.collectAsStateWithLifecycle()

    val uris by rememberUpdatedState(LocalUriHandler.current)
    LaunchedEffect(app) {
        // A new message replaces the one showing rather than queueing behind it.
        app.messages.collectLatest { message ->
            val link = message.link?.takeIf(::isWebAddress)
            val action = if (message.undo != null) "Undo" else link?.let { "Open" }
            val chosen = snackbar.showSnackbar(message.text, actionLabel = action, duration = if (action == null) SnackbarDuration.Short else SnackbarDuration.Long)
            if (chosen != SnackbarResult.ActionPerformed) return@collectLatest
            val undo = message.undo
            if (undo != null) undo() else if (link != null && !uris.opened(link)) snackbar.showSnackbar(NO_BROWSER)
        }
    }

    // A chat that moves to another account goes on under another id: stay with it.
    computers.forEach { vm ->
        key(vm.id) {
            LaunchedEffect(vm, navigator) {
                vm.moved.collect { moved -> moved.forEach { (from, to) -> navigator.follow(vm.id, from, to) } }
            }
        }
    }

    val pairingOffer by app.pairingOffer.collectAsStateWithLifecycle()
    LaunchedEffect(pairingOffer) {
        val offer = pairingOffer ?: return@LaunchedEffect
        if (navigator.top == PairingRoute(offer)) return@LaunchedEffect
        // One pairing at a time: a newer link replaces a pairing screen already open.
        navigator.removeAll { it is PairingRoute }
        navigator.select(Destination.Settings)
        navigator.push(PairingRoute(offer))
    }

    /** Opens [session] on [vm]'s computer, on its tab where its channel is known. */
    fun openSession(vm: MainViewModel, session: String) = navigator.openSession(vm.id, session, vm.agents.value?.tree?.placeOf(session))

    // A session the app's own notification asked for: its channel, on its
    // tab, beside the list showing, so Back returns there. Settings has no
    // list to show it beside, so it opens from Projects.
    val requested by app.requestedConversation.collectAsStateWithLifecycle()
    LaunchedEffect(requested) {
        val asked = requested ?: return@LaunchedEffect
        val session = asked.session
        if (session == null) {
            navigator.show(Destination.Attention)
            // Its list, not what was last open beside it.
            navigator.select(Destination.Attention)
            app.conversationOpened(asked)
            return@LaunchedEffect
        }
        // Opened from the notification, the app waits a moment for the
        // computer's list to name the session.
        app.byId(asked.computer)?.let { vm ->
            withTimeoutOrNull(PLACE_WAIT) { vm.agents.filterNotNull().first { it.tree.placeOf(session) != null } }
        }
        // It may have been removed from the phone meanwhile.
        app.byId(asked.computer)?.let { vm ->
            if (navigator.destination == Destination.Settings) navigator.select(Destination.Projects)
            openSession(vm, session)
        }
        app.conversationOpened(asked)
    }

    // Shared before there is a computer to send it to, it waits for one.
    val shared by app.shared.collectAsStateWithLifecycle()
    LaunchedEffect(shared, setUp) { if (shared != null && !setUp) app.sharedTooEarly() }
    var newChat by rememberSaveable(stateSaver = NewWorkTarget.Saver) { mutableStateOf<NewWorkTarget?>(null) }

    LaunchedEffect(computers) { navigator.keepTo(computers.mapTo(HashSet()) { it.id }) }

    val adaptive = currentWindowAdaptiveInfoV2()
    val suite = NavigationSuiteScaffoldDefaults.calculateFromAdaptiveInfo(adaptive)
    val top = navigator.top
    // Setting up and pairing take the whole screen. On a phone so does a
    // conversation or a channel, whose composer sits where the bar would,
    // and what an agent changed, which is read at length.
    val layout = when {
        !setUp || top is PairingRoute -> NavigationSuiteType.None
        (top is ConversationRoute || top is ChannelRoute || top is WorkItemRoute || top is HistoryRoute || top is UsageRoute) && suite == NavigationSuiteType.NavigationBar -> NavigationSuiteType.None
        else -> suite
    }

    // Asked to search from beside or over Projects, whose field finds everything.
    var searchAsked by remember { mutableStateOf(false) }

    fun openUsage(computer: String) {
        if (navigator.top != UsageRoute(computer)) navigator.push(UsageRoute(computer))
    }

    /** Opens [place], one of those [listed], with the others beside it. */
    fun readWork(place: WorkPlace, listed: List<WorkPlace>) {
        app.read(navigator.destination, listed)
        navigator.openWork(place.computer, place.item, listed = true)
    }

    /** What to know or change of [computer]; the list of them is a step back. */
    fun openComputer(computer: String) {
        navigator.show(Destination.Settings)
        navigator.removeAll { it is ComputerRoute || it is ConnectionRoute }
        navigator.push(ComputerRoute(computer))
    }

    val pair: () -> Unit = {
        navigator.show(Destination.Settings)
        if (navigator.top !is PairingRoute) navigator.push(PairingRoute())
    }
    /** A chat just started on [computer], in the channel at [place]. */
    val openStarted: (String, String) -> Unit = { computer, place ->
        app.usedLast(computer)
        navigator.openChannel(computer, place)
    }
    val listDetail = rememberListDetailSceneStrategy<NavKey>()
    val provider = entryProvider {
        entry<ProjectsRoute>(
            metadata = ListDetailSceneStrategy.listPane(Destination.Projects) { ChoosePlaceholder("Choose a channel, chat or terminal to open it here.") },
        ) {
            PaneSides(ListDetailPaneScaffoldRole.List) {
                ProjectsScreen(
                    app = app,
                    snackbar = snackbar,
                    selected = navigator.stacks.getValue(Destination.Projects).last() as? ChannelRoute,
                    onOpen = navigator::openChannel,
                    onOpenSession = ::openSession,
                    onOpenStarted = openStarted,
                    searchAsked = searchAsked,
                    onSearching = { searchAsked = false },
                    onHistory = { if (navigator.top !is HistoryRoute) navigator.push(HistoryRoute) },
                    onComputer = ::openComputer,
                )
            }
        }
        entry<AttentionRoute>(
            metadata = ListDetailSceneStrategy.listPane(Destination.Attention) { ChoosePlaceholder("Choose one to answer or read it here.") },
        ) {
            PaneSides(ListDetailPaneScaffoldRole.List) {
                AttentionScreen(
                    app = app,
                    snackbar = snackbar,
                    selected = navigator.stacks.getValue(Destination.Attention).last().let { top ->
                        ((top as? ChannelRoute)?.marked ?: (top as? ConversationRoute)?.session)?.let { Selected((top as ComputerKey).computer, it) }
                    },
                    onOpen = ::openSession,
                    onRead = ::readWork,
                    onComputer = ::openComputer,
                )
            }
        }
        entry<WorkRoute>(
            metadata = ListDetailSceneStrategy.listPane(Destination.Work) { ChoosePlaceholder("Choose a branch or pull request to read it here.") },
        ) {
            PaneSides(ListDetailPaneScaffoldRole.List) {
                WorkScreen(
                    app = app,
                    snackbar = snackbar,
                    // An agent opened from an item's page leaves the item marked.
                    selected = navigator.stacks.getValue(Destination.Work).firstNotNullOfOrNull { it as? WorkItemRoute },
                    onOpenWork = ::readWork,
                    onOpenSession = ::openSession,
                    onComputer = ::openComputer,
                )
            }
        }
        entry<HistoryRoute>(metadata = ListDetailSceneStrategy.detailPane(Destination.Projects)) {
            val besideList = LocalListDetailSceneScope.current
                ?.scaffoldTransitionScope?.scaffoldStateTransition?.targetState
                ?.get(ListDetailPaneScaffoldRole.List) == PaneAdaptedValue.Expanded
            PaneSides(ListDetailPaneScaffoldRole.Detail) {
                HistoryScreen(
                    app = app,
                    snackbar = snackbar,
                    onBack = if (besideList) null else navigator::back,
                    onOpen = ::openSession,
                    onSearch = {
                        if (!besideList) navigator.back()
                        searchAsked = true
                    },
                    onComputer = ::openComputer,
                )
            }
        }
        entry<ConversationRoute>(
            clazzContentKey = { "conversation/${it.from}/${it.computer}/${it.session}" },
            metadata = { ListDetailSceneStrategy.detailPane(it.from) },
        ) { route ->
            val vm = app.byId(route.computer) ?: return@entry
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
                    onSettings = { openComputer(vm.id) },
                    onUsage = { openUsage(vm.id) },
                )
            }
        }
        entry<ChannelRoute>(
            // The same screen on another tab, as when asked for one, keeps its state.
            clazzContentKey = { "channel/${it.from}/${it.computer}/${it.place}" },
            metadata = { ListDetailSceneStrategy.detailPane(it.from) },
        ) { route ->
            val vm = app.byId(route.computer) ?: return@entry
            val besideList = LocalListDetailSceneScope.current
                ?.scaffoldTransitionScope?.scaffoldStateTransition?.targetState
                ?.get(ListDetailPaneScaffoldRole.List) == PaneAdaptedValue.Expanded
            PaneSides(ListDetailPaneScaffoldRole.Detail) {
                ChannelScreen(
                    vm = vm,
                    route = route,
                    snackbar = snackbar,
                    onBack = if (besideList) null else navigator::back,
                    onSettings = { openComputer(vm.id) },
                    onUsage = { openUsage(vm.id) },
                    onShown = { navigator.showTab(route.from, vm.id, route.place, it) },
                    onOpenWork = { navigator.openWork(vm.id, it) },
                    onOpenTab = { navigator.openChannel(vm.id, route.place, it) },
                )
            }
        }
        entry<WorkItemRoute>(
            // Those of a list are pages of one screen.
            clazzContentKey = { if (it.listed) "work/${it.from}" else "work/${it.from}/${it.computer}/${it.item}" },
            metadata = { ListDetailSceneStrategy.detailPane(it.from) },
        ) { route ->
            val besideList = LocalListDetailSceneScope.current
                ?.scaffoldTransitionScope?.scaffoldStateTransition?.targetState
                ?.get(ListDetailPaneScaffoldRole.List) == PaneAdaptedValue.Expanded
            // Opened over a conversation, it needs a way back to it even beside the list.
            val overAnother = navigator.stacks.getValue(route.from).indexOf(route) > 1
            val reading by app.reading.collectAsStateWithLifecycle()
            val alone = remember(route.place) { listOf(route.place) }
            val list = remember(reading, computers) { reading[route.from]?.filter { on -> computers.any { it.id == on.computer } } }
            PaneSides(ListDetailPaneScaffoldRole.Detail) {
                WorkPages(
                    // The list it was opened from is forgotten with the app's process.
                    list?.takeIf { route.listed && route.place in it } ?: alone,
                    route.place,
                    onShown = { if (route.listed) navigator.showWork(route.from, it) },
                ) { page ->
                    val vm = app.byId(page.place.computer) ?: return@WorkPages
                    WorkItemScreen(
                        vm = vm,
                        id = page.place.item,
                        snackbar = snackbar,
                        onBack = if (besideList && !overAnother) null else navigator::back,
                        onOpenSession = { openSession(vm, it) },
                        onSettings = { openComputer(vm.id) },
                        shown = page.shown,
                        onNext = page.onNext,
                        more = page.more,
                        position = page.position,
                        onUsage = { openUsage(vm.id) },
                        onStart = { project, about -> newChat = NewWorkTarget.of(project, computer = vm.id, about = about) },
                    )
                }
            }
        }
        entry<SettingsRoute> {
            SettingsScreen(
                app = app,
                lock = lock,
                snackbar = snackbar,
                onPair = pair,
                onSetUpByHand = { navigator.push(HandSetupRoute) },
                onComputer = { navigator.push(ComputerRoute(it)) },
                onLicenses = {
                    val route = LicensesRoute()
                    if (navigator.top != route) navigator.push(route)
                },
            )
        }
        entry<LicensesRoute>(clazzContentKey = { "licenses/${it.library.orEmpty()}" }) { route ->
            LicensesScreen(
                library = route.library,
                snackbar = snackbar,
                onBack = navigator::back,
                onOpen = {
                    val next = LicensesRoute(it)
                    if (navigator.top != next) navigator.push(next)
                },
            )
        }
        entry<ComputerRoute>(clazzContentKey = { "computer/${it.computer}" }) { route ->
            ComputerScreen(
                app = app,
                vm = app.byId(route.computer) ?: return@entry,
                snackbar = snackbar,
                onBack = navigator::back,
                onUsage = { openUsage(route.computer) },
                onConnection = { navigator.push(ConnectionRoute(route.computer)) },
                onPairAgain = pair,
            )
        }
        entry<ConnectionRoute>(clazzContentKey = { "connection/${it.computer}" }) { route ->
            ConnectionScreen(app, app.byId(route.computer) ?: return@entry, snackbar, onBack = navigator::back, onSaved = navigator::back)
        }
        entry<HandSetupRoute> {
            ConnectionScreen(
                app, vm = null, snackbar,
                onBack = navigator::back,
                onSaved = {
                    navigator.removeAll { it is HandSetupRoute || it is PairingRoute }
                    navigator.show(Destination.Projects)
                },
            )
        }
        entry<UsageRoute>(clazzContentKey = { "usage/${it.computer}" }) { route ->
            UsageScreen(
                vm = app.byId(route.computer) ?: return@entry,
                snackbar = snackbar,
                onBack = navigator::back,
                onSettings = { openComputer(route.computer) },
            )
        }
        entry<PairingRoute> { route ->
            PairingScreen(
                link = { if (route.offer == 0L) null else app.takePairingLink(route.offer) },
                onBack = navigator::back,
                onPaired = {
                    // Paired: on to the new computer's projects, with nothing to go back to.
                    navigator.removeAll { it is PairingRoute || it is ComputerRoute || it is ConnectionRoute || it is HandSetupRoute }
                    navigator.show(Destination.Projects)
                },
                onManual = {
                    navigator.back()
                    if (navigator.top != HandSetupRoute) navigator.push(HandSetupRoute)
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
    CompositionLocalProvider(
        LocalRepeatedProjects provides repeated,
    ) {
        LockGate(lock) {
            DisposableEffect(escape, navigator) {
                escape.handler = { navigator.escape(returnFocus, setUp = app.current.value != null) }
                onDispose { escape.handler = null }
            }
            // One at a time, whichever computer needs it.
            if (navigator.showsHostKeyDialogs) HostKeyDialogs(computers, onPairAgain = pair)
            if (setUp && top !is PairingRoute) UnsentMessageDialog(computers, onOpen = ::openSession)
            shared?.takeIf { setUp && top !is PairingRoute }?.let { given ->
                key(given) { ShareSheet(app, given, onNewChat = { newChat = it }) }
            }
            newChat?.let { target ->
                NewChatSheet(
                    app, target,
                    onChange = { newChat = it },
                    onStarted = { computer, place ->
                        navigator.show(Destination.Projects)
                        openStarted(computer, place)
                    },
                    onDismiss = { newChat = null },
                )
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
                                if (destination == Destination.Attention && attention.unseen) {
                                    BadgedBox(badge = {
                                        if (attention.count > 0) Badge { Text(if (attention.count > 99) "99+" else attention.count.toString()) } else Badge()
                                    }) {
                                        Icon(destinationIcon(destination, selected), contentDescription = null)
                                    }
                                } else {
                                    Icon(destinationIcon(destination, selected), contentDescription = null)
                                }
                            },
                            label = { Text(destination.label, maxLines = 1, overflow = TextOverflow.Ellipsis) },
                            modifier = if (destination == Destination.Attention) {
                                Modifier.semantics { contentDescription = attentionDescription(attention.count, attention.unseen) }
                            } else {
                                Modifier
                            },
                        )
                    }
                },
            ) {
                // Until a computer is set up there is nowhere else to go, so back
                // from setup leaves the app.
                val shown = if (setUp) navigator.shown else listOf(Destination.Settings)
                CompositionLocalProvider(LocalReturnFocus provides returnFocus, LocalTopAsked provides navigator.topAsked) {
                    NavDisplay(
                        entries = shown.flatMap { entries.getValue(it) },
                        sceneStrategies = listOf(listDetail),
                        onBack = navigator::back,
                    )
                }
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

@file:OptIn(ExperimentalMaterial3Api::class)

package dev.cagents.mobile.android.ui

import androidx.compose.foundation.horizontalScroll
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.BoxWithConstraints
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.Spacer
import androidx.compose.foundation.layout.WindowInsets
import androidx.compose.foundation.layout.WindowInsetsSides
import androidx.compose.foundation.layout.consumeWindowInsets
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.heightIn
import androidx.compose.foundation.layout.navigationBarsPadding
import androidx.compose.foundation.layout.only
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.safeDrawing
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
import androidx.compose.material3.PrimaryScrollableTabRow
import androidx.compose.material3.Scaffold
import androidx.compose.material3.SnackbarHost
import androidx.compose.material3.SnackbarHostState
import androidx.compose.material3.Surface
import androidx.compose.material3.Tab
import androidx.compose.material3.Text
import androidx.compose.material3.TextButton
import androidx.compose.material3.TopAppBar
import androidx.compose.runtime.Composable
import androidx.compose.runtime.CompositionLocalProvider
import androidx.compose.runtime.DisposableEffect
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.getValue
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
import androidx.compose.ui.semantics.clearAndSetSemantics
import androidx.compose.ui.semantics.contentDescription
import androidx.compose.ui.text.TextStyle
import androidx.compose.ui.text.font.FontFamily
import androidx.compose.ui.text.rememberTextMeasurer
import androidx.compose.ui.text.style.TextOverflow
import androidx.compose.ui.unit.Dp
import androidx.compose.ui.unit.dp
import androidx.compose.ui.unit.sp
import androidx.lifecycle.compose.collectAsStateWithLifecycle
import dev.cagents.mobile.client.ChannelPlace
import dev.cagents.mobile.client.RowMark
import dev.cagents.mobile.client.TerminalView
import dev.cagents.mobile.client.computerName
import dev.cagents.mobile.client.place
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
 * tab moves between them. Nothing here starts work: the computer can't yet
 * be asked to from the phone.
 */
@Composable
fun ChannelScreen(
    vm: MainViewModel,
    route: ChannelRoute,
    snackbar: SnackbarHostState,
    /** Null while the list shows beside the channel, which needs no way back to it. */
    onBack: (() -> Unit)?,
    onSettings: () -> Unit,
) {
    val agents by vm.agents.collectAsStateWithLifecycle()
    val link by vm.link.collectAsStateWithLifecycle()
    val settings by vm.settings.collectAsStateWithLifecycle()
    val tree = agents?.tree
    val dismissed = agents?.dismissed.orEmpty()
    val place = remember(tree, route.place) { tree?.place(route.place) }
    val tabs = place?.tabs.orEmpty()

    // The tab showing, by session, so it stays put as tabs come and go.
    var current by rememberSaveable(route.place) { mutableStateOf<String?>(null) }
    LaunchedEffect(place != null, route.tab) {
        if (place == null) return@LaunchedEffect
        val asked = route.tab?.takeIf { tab -> tabs.any { it.id == tab } }
        if (asked != null) current = asked else if (current == null) current = place.opening(dismissed)?.id
    }
    val latestTabs by rememberUpdatedState(tabs)
    val pager = rememberPagerState(initialPage = tabs.indexOfFirst { it.id == current }.coerceAtLeast(0)) { latestTabs.size }
    val scope = rememberCoroutineScope()
    // Following the tab showing as tabs open and close, or another is asked for.
    LaunchedEffect(current, tabs.map { it.id }) {
        val index = tabs.indexOfFirst { it.id == current }
        when {
            index >= 0 -> if (pager.currentPage != index) pager.scrollToPage(index)
            // Gone: the tab now in its place shows.
            tabs.isNotEmpty() && current != null -> current = tabs[pager.currentPage.coerceAtMost(tabs.lastIndex)].id
        }
    }
    LaunchedEffect(pager) {
        snapshotFlow { pager.settledPage }.collect { page -> latestTabs.getOrNull(page)?.let { current = it.id } }
    }

    val shown = tabs.getOrNull(pager.currentPage)
    val chat = shown?.let(::showsConversation) == true
    val density = LocalDensity.current
    var chrome by remember { mutableStateOf(Dp.Unspecified) }
    val computer = computerName(settings.name, link.host, settings.host).ifBlank { "your computer" }

    CompositionLocalProvider(LocalLive provides link.live) {
        Scaffold(
            // A conversation's tab shows the snackbar above its composer.
            snackbarHost = { if (!chat) SnackbarHost(snackbar) },
            // Each tab keeps clear of the navigation bar and keyboard itself.
            contentWindowInsets = WindowInsets.safeDrawing.only(WindowInsetsSides.Horizontal),
            topBar = {
                Column(Modifier.onSizeChanged { chrome = with(density) { it.height.toDp() } }) {
                    TopAppBar(
                        navigationIcon = {
                            onBack?.let { IconButton(onClick = it) { Icon(Icons.AutoMirrored.Outlined.ArrowBack, "Back") } }
                        },
                        title = { PlaceTitle(place, route.place) },
                    )
                    if (tabs.isNotEmpty()) {
                        PrimaryScrollableTabRow(
                            selectedTabIndex = pager.currentPage.coerceAtMost(tabs.lastIndex),
                            edgePadding = 8.dp,
                        ) {
                            tabs.forEachIndexed { index, session ->
                                Tab(
                                    selected = pager.currentPage == index,
                                    onClick = {
                                        current = session.id
                                        scope.launch { pager.animateScrollToPage(index) }
                                    },
                                    text = { SessionTab(session, RowMark.stateOf(session, dismissed)) },
                                )
                            }
                        }
                    }
                    // A conversation says how current it is itself.
                    if (!chat) {
                        val terminal = remember(vm) { vm.remote.map { it.terminal } }.collectAsStateWithLifecycle(null).value
                        ConnectionBanner(
                            connection = link.connection,
                            hasData = if (shown != null) terminal?.session == shown.id && terminal.screen != null else link.loaded,
                            live = link.live,
                            lastHeard = link.lastHeard,
                            computer = computer,
                            onRetry = vm::retryNow,
                            onSettings = onSettings,
                            onReviewHostKey = vm::reviewHostKey,
                        )
                    }
                }
            },
        ) { padding ->
            Box(Modifier.fillMaxSize().padding(padding).consumeWindowInsets(padding)) {
                when {
                    tree == null -> Box(Modifier.fillMaxSize(), Alignment.Center) { CircularProgressIndicator() }
                    place == null -> EmptyState(
                        DesktopMark.Channel,
                        if (route.place.startsWith("channel/")) "This channel is closed" else "This session is closed",
                        "It's no longer open on $computer.",
                    )
                    tabs.isEmpty() -> EmptyState(
                        DesktopMark.Channel,
                        "Nothing open in ${placeTitle(place)}",
                        "Agents and terminals opened in this channel on $computer show here as tabs.",
                        Modifier.navigationBarsPadding(),
                    )
                    else -> HorizontalPager(pager, Modifier.fillMaxSize(), key = { latestTabs[it].id }) { page ->
                        val session = latestTabs[page]
                        val settled = page == pager.settledPage
                        when {
                            showsConversation(session) -> ConversationScreen(
                                vm, session.id, snackbar,
                                onBack = null,
                                onSettings = onSettings,
                                inChannel = InChannel(above = { chrome }, shown = settled),
                            )
                            session.surface == SessionSurface.Terminal && session.terminalWatchable ->
                                TerminalPane(vm, session, following = settled, onSettings)
                            else -> Unavailable(session, computer)
                        }
                    }
                }
            }
        }
    }
}

/** Whether [session]'s tab is its conversation. */
private fun showsConversation(session: Session): Boolean = session.surface != SessionSurface.Terminal && session.watchable

/** What a place is called: its channel's title, or its session's. */
private fun placeTitle(place: ChannelPlace): String =
    place.channel?.let { it.title.ifBlank { "New channel" } } ?: place.tabs.firstOrNull()?.let(::sessionTitle) ?: "Session"

/** The bar's title: the place's name, and beneath it its project and worktree. */
@Composable
private fun PlaceTitle(place: ChannelPlace?, key: String) {
    Column {
        Text(
            place?.let(::placeTitle) ?: if (key.startsWith("channel/")) "Channel" else "Session",
            maxLines = 1,
            overflow = TextOverflow.Ellipsis,
        )
        if (place != null) {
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

/**
 * A session's tab, as the desktop's: its provider's mark, or a terminal's
 * glyph for a plain terminal, its name, and the mark of its state.
 */
@Composable
private fun SessionTab(session: Session, state: dev.cagents.mobile.client.RowState?) {
    val title = sessionTitle(session)
    Row(
        Modifier
            .alpha(if (session.exited) 0.6f else 1f)
            .clearAndSetSemantics {
                contentDescription = listOfNotNull(title, state?.let(::rowStateLabel), "ended".takeIf { session.exited }).joinToString(", ")
            },
        verticalAlignment = Alignment.CenterVertically,
        horizontalArrangement = Arrangement.spacedBy(6.dp),
    ) {
        when {
            hasProviderMark(session.provider) -> ProviderMark(session.provider, 16.dp)
            else -> Icon(
                if (session.provider.isNullOrBlank()) DesktopMark.Terminal else DesktopMark.Agent,
                null,
                Modifier.size(16.dp),
            )
        }
        Text(title, maxLines = 1, overflow = TextOverflow.Ellipsis, modifier = Modifier.widthIn(max = 160.dp))
        state?.let { RowStateMark(it, size = 16.dp) }
    }
}

/**
 * A terminal agent's tab: its screen as the computer last sent it, in a
 * fixed-width font fitted to the width where it can be read, else scrolling
 * sideways. Followed while it is the tab showing; the phone can't type into
 * it.
 */
@Composable
private fun TerminalPane(vm: MainViewModel, session: Session, following: Boolean, onSettings: () -> Unit) {
    DisposableEffect(session.id, following) {
        if (following) vm.watchTerminal(session.id)
        onDispose { if (following) vm.unwatchTerminal(session.id) }
    }
    val view: TerminalView? by remember(vm, session.id) {
        vm.remote.map { remote -> remote.terminal?.takeIf { it.session == session.id } }.distinctUntilChanged()
    }.collectAsStateWithLifecycle(null)
    val live = LocalLive.current
    val now = rememberNow()
    val screen = view?.screen
    Column(Modifier.fillMaxSize().navigationBarsPadding()) {
        Row(
            Modifier.fillMaxWidth().heightIn(min = 48.dp).padding(horizontal = 16.dp),
            verticalAlignment = Alignment.CenterVertically,
        ) {
            ActivityMark(session.activity, session.exited, Modifier.size(14.dp))
            Spacer(Modifier.width(6.dp))
            Text(
                listOfNotNull(
                    activityLabel(session.activity, session.exited),
                    session.providerLabel?.takeIf { it.isNotBlank() },
                    "Terminal",
                    screen?.lastOutputAt?.let { relativeAge(it, now) }?.let { "output $it" },
                ).joinToString(" · "),
                style = MaterialTheme.typography.labelMedium,
                color = MaterialTheme.colorScheme.onSurfaceVariant,
                maxLines = 1,
                overflow = TextOverflow.Ellipsis,
            )
        }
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
            if (screen?.clipped == true) {
                "Read-only, and only part of the screen fits. Answer it in its terminal on the computer."
            } else {
                "Read-only. Answer it in its terminal on the computer."
            },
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

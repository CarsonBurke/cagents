package dev.cagents.mobile.android.ui

import androidx.compose.foundation.clickable
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.PaddingValues
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.RowScope
import androidx.compose.foundation.layout.Spacer
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.height
import androidx.compose.foundation.layout.heightIn
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.size
import androidx.compose.foundation.layout.widthIn
import androidx.compose.foundation.lazy.LazyListState
import androidx.compose.foundation.shape.RoundedCornerShape
import androidx.compose.material3.CircularProgressIndicator
import androidx.compose.material3.ExperimentalMaterial3Api
import androidx.compose.material3.ExtendedFloatingActionButton
import androidx.compose.material3.Icon
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.Scaffold
import androidx.compose.material3.SnackbarHost
import androidx.compose.material3.SnackbarHostState
import androidx.compose.material3.Surface
import androidx.compose.material3.Text
import androidx.compose.material.icons.Icons
import androidx.compose.material.icons.outlined.Add
import androidx.compose.material.icons.outlined.Info
import androidx.compose.material.icons.outlined.KeyboardArrowDown
import androidx.compose.material3.TopAppBar
import androidx.compose.material3.TopAppBarDefaults
import androidx.compose.material3.adaptive.ExperimentalMaterial3AdaptiveApi
import androidx.compose.material3.adaptive.layout.ThreePaneScaffoldScope
import androidx.compose.runtime.Composable
import androidx.compose.runtime.CompositionLocalProvider
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableLongStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.draw.clip
import androidx.compose.ui.graphics.vector.ImageVector
import androidx.compose.ui.input.nestedscroll.nestedScroll
import androidx.compose.ui.semantics.Role
import androidx.compose.ui.semantics.heading
import androidx.compose.ui.semantics.semantics
import androidx.compose.ui.text.style.TextAlign
import androidx.compose.ui.text.style.TextOverflow
import androidx.compose.ui.unit.dp
import androidx.lifecycle.compose.collectAsStateWithLifecycle
import dev.cagents.mobile.client.ConnectionState
import dev.cagents.mobile.client.RemoteState
import dev.cagents.mobile.protocol.Feature
import dev.cagents.mobile.protocol.Project
import dev.cagents.mobile.protocol.Session
import kotlin.time.TimeMark
import kotlinx.coroutines.delay

/**
 * A top-level destination's frame: its name, the computer it shows, what the
 * connection is doing, and [content] once the computer has sent its list.
 */
@Composable
fun DestinationScaffold(
    title: String,
    vm: MainViewModel,
    snackbar: SnackbarHostState,
    onSettings: () -> Unit,
    /** Changes which computer shows; null with only one. */
    onChooseComputer: (() -> Unit)? = null,
    /** Starts a new chat, from a button over the content; null where none can start. */
    onNewChat: (() -> Unit)? = null,
    /** Whether that button has room for its words. */
    newChatInFull: () -> Boolean = { true },
    /** What the bar offers beside its title. */
    actions: @Composable RowScope.(link: Link) -> Unit = {},
    content: @Composable (link: Link, padding: PaddingValues) -> Unit,
) {
    val remote by vm.link.collectAsStateWithLifecycle()
    val computer by vm.name.collectAsStateWithLifecycle()
    CompositionLocalProvider(LocalLive provides remote.live, LocalClockAhead provides remote.clockAhead) {
        DestinationFrame(
            title, "On $computer", snackbar, onChooseComputer, onNewChat, newChatInFull,
            actions = { actions(remote) },
            banner = {
                ConnectionBanner(
                    connection = remote.connection,
                    hasData = remote.loaded,
                    live = remote.live,
                    lastHeard = remote.lastHeard,
                    computer = computer,
                    onRetry = vm::retryNow,
                    onSettings = onSettings,
                    onReviewHostKey = vm::reviewHostKey,
                )
            },
        ) { padding ->
            if (!remote.loaded) {
                Box(Modifier.fillMaxSize().padding(padding), Alignment.Center) {
                    // Only while nothing has gone wrong yet; after a failure the banner says why and what to do.
                    val connection = remote.connection
                    if (connection == ConnectionState.Connected || connection == ConnectionState.Unresponsive ||
                        (connection is ConnectionState.Connecting && connection.lastFailure == null)
                    ) {
                        CircularProgressIndicator()
                    }
                }
            } else {
                content(remote, padding)
            }
        }
    }
}

/** A top-level destination's bars: its title and [place], New chat over the [content], and a [banner] beneath the title. */
@OptIn(ExperimentalMaterial3Api::class)
@Composable
internal fun DestinationFrame(
    title: String,
    place: String,
    snackbar: SnackbarHostState,
    onChooseComputer: (() -> Unit)?,
    onNewChat: (() -> Unit)?,
    newChatInFull: () -> Boolean = { true },
    actions: @Composable RowScope.() -> Unit = {},
    banner: @Composable () -> Unit = {},
    content: @Composable (padding: PaddingValues) -> Unit,
) {
    val scrollBehavior = TopAppBarDefaults.pinnedScrollBehavior()
    Scaffold(
        modifier = Modifier.nestedScroll(scrollBehavior.nestedScrollConnection),
        snackbarHost = { SnackbarHost(snackbar) },
        floatingActionButton = {
            if (onNewChat != null) {
                ExtendedFloatingActionButton(
                    text = { Text("New chat") },
                    // The button leaves its text out of what it is called, so the icon says it.
                    icon = { Icon(Icons.Outlined.Add, "New chat") },
                    onClick = onNewChat,
                    expanded = newChatInFull(),
                    modifier = Modifier.clearOfSides(),
                )
            }
        },
        topBar = {
            Column {
                TopAppBar(title = { ScreenTitle(title, place, onChooseComputer) }, actions = actions, scrollBehavior = scrollBehavior)
                banner()
            }
        },
        content = content,
    )
}

/** A screen's [title] over the [place] it shows, which with [onChoose] opens the others. */
@Composable
internal fun ScreenTitle(title: String, place: String, onChoose: (() -> Unit)?) {
    Column(
        if (onChoose == null) {
            Modifier
        } else {
            // All of it is the button, as the second line alone is too small to tap.
            Modifier
                .clip(RoundedCornerShape(8.dp))
                .clickable(onClickLabel = "Change computer", role = Role.DropdownList, onClick = onChoose)
                .heightIn(min = 48.dp)
                .padding(end = 8.dp)
        },
        verticalArrangement = Arrangement.Center,
    ) {
        Text(title, maxLines = 1, overflow = TextOverflow.Ellipsis)
        OnComputer(place, onChoose)
    }
}

/** The line beneath a title saying where it is. */
@Composable
internal fun OnComputer(place: String, onChoose: (() -> Unit)?) {
    val color = if (onChoose == null) MaterialTheme.colorScheme.onSurfaceVariant else MaterialTheme.colorScheme.primary
    Row(verticalAlignment = Alignment.CenterVertically) {
        Text(
            place,
            style = MaterialTheme.typography.labelMedium,
            color = color,
            maxLines = 1,
            overflow = TextOverflow.Ellipsis,
            modifier = Modifier.weight(1f, fill = false),
        )
        if (onChoose != null) Icon(Icons.Outlined.KeyboardArrowDown, null, Modifier.size(18.dp), tint = color)
    }
}

/** Room at the end of a list for the button over it, so its last row can scroll clear. */
internal val NewChatRoom = 88.dp

/**
 * Whether none of what the list shows is in the room it keeps at its end for
 * the button over it, as when it is short or scrolled to its end.
 */
internal val LazyListState.endIsClear: Boolean
    get() = with(layoutInfo) {
        val last = visibleItemsInfo.lastOrNull() ?: return true
        last.index == totalItemsCount - 1 && last.offset + last.size <= viewportEndOffset - afterContentPadding
    }

/** Whether the list is where it starts. */
internal val LazyListState.atTop: Boolean get() = firstVisibleItemIndex == 0 && firstVisibleItemScrollOffset == 0

/** Whether a new chat can start: the computer lets the phone start work, and has a project open. */
internal val Link.canStartChat: Boolean get() = startWork && !projects.isNullOrEmpty()

/** What a destination's frame and lists need of [RemoteState], and no more. */
data class Link(
    val connection: ConnectionState,
    val live: Boolean,
    val lastHeard: TimeMark?,
    /** Whether the computer has sent its list. */
    val loaded: Boolean,
    val projects: List<Project>?,
    /** Whether the computer arranges sessions as its sidebar does, assumed until it has said. */
    val sidebar: Boolean,
    /** The name the computer reports for itself. */
    val host: String?,
    /** Whether the person can start work here: the computer serves it, and names its projects. */
    val startWork: Boolean,
    /** Whether the computer could start work but this phone's pairing doesn't allow it; pairing again does. */
    val startWorkWithheld: Boolean,
    /** Whether the computer lists its work in progress. */
    val work: Boolean,
    /** Whether the person can commit, push and open pull requests here. */
    val publish: Boolean,
    /** Whether the computer could but this phone's pairing doesn't allow it. */
    val publishWithheld: Boolean,
    /** Whether the person can merge pull requests here. */
    val merge: Boolean,
    /** Whether the computer could but doesn't allow this phone to. */
    val mergeWithheld: Boolean,
    /** Whether the computer finds the conversations its providers keep. */
    val history: Boolean,
    /** Whether the computer tells what its accounts have left, to a phone that may start work. */
    val usage: Boolean,
    /** Whether the person can choose the account new agents start on. */
    val accountDefault: Boolean,
    /** How far the computer's clock is ahead of the phone's; see [RemoteState.clockAhead]. */
    val clockAhead: Long,
) {
    constructor(remote: RemoteState) : this(
        remote.connection,
        remote.live,
        remote.lastHeard,
        remote.sessions != null,
        remote.projects,
        remote.welcome?.supports(Feature.Sidebar) ?: true,
        remote.welcome?.host,
        remote.supports(Feature.StartWork) && remote.projects != null,
        remote.withholds(Feature.StartWork),
        remote.supports(Feature.Work),
        remote.supports(Feature.Publish),
        remote.withholds(Feature.Publish),
        remote.supports(Feature.Merge),
        remote.withholds(Feature.Merge),
        remote.supports(Feature.History) && remote.projects != null,
        remote.supports(Feature.Usage),
        remote.supports(Feature.AccountDefault) && remote.supports(Feature.StartWork),
        remote.clockAhead,
    )
}

/** Now, to the minute: ages are recomputed once a minute, not on every frame. */
@Composable
fun rememberNow(): Long {
    var now by remember { mutableLongStateOf(System.currentTimeMillis()) }
    LaunchedEffect(Unit) {
        while (true) {
            delay(60_000)
            now = System.currentTimeMillis()
        }
    }
    return now
}

/** What an empty destination says: what would be here, and where it comes from. */
@Composable
fun EmptyState(
    icon: ImageVector,
    title: String,
    body: String,
    modifier: Modifier = Modifier,
    /** What the person can do about it, beneath the body. */
    action: (@Composable () -> Unit)? = null,
) {
    Column(
        modifier.fillMaxSize().padding(32.dp),
        verticalArrangement = Arrangement.Center,
        horizontalAlignment = Alignment.CenterHorizontally,
    ) {
        Icon(icon, null, Modifier.size(40.dp), tint = MaterialTheme.colorScheme.onSurfaceVariant)
        Spacer(Modifier.height(16.dp))
        Text(
            title,
            style = MaterialTheme.typography.titleMedium,
            textAlign = TextAlign.Center,
            modifier = Modifier.semantics { heading() },
        )
        Spacer(Modifier.height(8.dp))
        Text(
            body,
            style = MaterialTheme.typography.bodyMedium,
            color = MaterialTheme.colorScheme.onSurfaceVariant,
            textAlign = TextAlign.Center,
            modifier = Modifier.widthIn(max = 420.dp),
        )
        if (action != null) {
            Spacer(Modifier.height(24.dp))
            action()
        }
    }
}

/** A note at the top of a list about what the phone can't show yet. */
@Composable
fun Notice(text: String) {
    Surface(
        color = MaterialTheme.colorScheme.surfaceContainerHigh,
        shape = MaterialTheme.shapes.medium,
        modifier = Modifier.fillMaxWidth().clearOfSides().padding(horizontal = 12.dp, vertical = 8.dp),
    ) {
        Row(Modifier.padding(16.dp), horizontalArrangement = Arrangement.spacedBy(12.dp)) {
            Icon(Icons.Outlined.Info, null, tint = MaterialTheme.colorScheme.onSurfaceVariant)
            Text(text, style = MaterialTheme.typography.bodyMedium)
        }
    }
}

/** The detail pane beside a list on a wide screen, before anything is chosen. */
@OptIn(ExperimentalMaterial3AdaptiveApi::class)
@Composable
fun ThreePaneScaffoldScope.ChoosePlaceholder(text: String) {
    Box(Modifier.fillMaxSize().padding(32.dp), Alignment.Center) {
        Text(
            text,
            style = MaterialTheme.typography.bodyLarge,
            color = MaterialTheme.colorScheme.onSurfaceVariant,
            textAlign = TextAlign.Center,
        )
    }
}

/**
 * What a session is called, and what that name already says, so the lines
 * beside it needn't say it again. One the provider hasn't named yet, such as
 * a terminal agent before its first title, is called by what it is and the
 * project it works in, "Claude Code in journal", as the desktop calls it, so
 * a notification still says which it is.
 */
data class SessionName(
    val text: String,
    /** The provider's label, when the name says it. */
    val provider: String? = null,
    /** The project, or outside every project the folder, when the name says it. */
    val folder: String? = null,
) {
    /** [label], unless this name says it already. */
    fun besideIt(label: String?): String? = label?.takeIf { it.isNotBlank() && it != provider }

    /** [place], a project's name, unless this name says it already. */
    fun placeBesideIt(place: String?): String? = place?.takeIf { it.isNotBlank() && it != folder }
}

fun sessionName(session: Session): SessionName {
    session.title?.takeIf { it.isNotBlank() }?.let { return SessionName(it) }
    val provider = session.providerLabel?.takeIf { it.isNotBlank() }
    val folder = sessionFolder(session)
    return when {
        provider != null && folder != null -> SessionName("$provider in $folder", provider, folder)
        provider != null -> SessionName(provider, provider)
        folder != null -> SessionName("Untitled in $folder", folder = folder)
        else -> SessionName("Untitled")
    }
}

fun sessionTitle(session: Session): String = sessionName(session).text

/**
 * Where a session works, as the desktop names an unnamed one: by its
 * project, else, outside every project, by its folder's name.
 */
private fun sessionFolder(session: Session): String? =
    session.project?.takeIf { it.isNotBlank() }
        ?: session.directory?.trimEnd('/', '\\')?.substringAfterLast('/')?.substringAfterLast('\\')?.takeIf { it.isNotBlank() }

/** Where a session works, down to its worktree, by branch, outside the main checkout. */
internal fun sessionPlace(session: Session): String? =
    listOfNotNull(sessionFolder(session), session.worktree?.takeIf { it.isNotBlank() }).joinToString(" \u00b7 ").ifBlank { null }

package dev.cagents.mobile.android.ui

import androidx.activity.compose.BackHandler
import androidx.compose.foundation.background
import androidx.compose.foundation.border
import androidx.compose.foundation.clickable
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.ExperimentalLayoutApi
import androidx.compose.foundation.layout.PaddingValues
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.Spacer
import androidx.compose.foundation.layout.WindowInsets
import androidx.compose.foundation.layout.consumeWindowInsets
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.heightIn
import androidx.compose.foundation.layout.imePadding
import androidx.compose.foundation.layout.isImeVisible
import androidx.compose.foundation.layout.offset
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.size
import androidx.compose.foundation.layout.sizeIn
import androidx.compose.foundation.layout.width
import androidx.compose.foundation.lazy.LazyColumn
import androidx.compose.foundation.lazy.LazyListScope
import androidx.compose.foundation.lazy.LazyListState
import androidx.compose.foundation.lazy.rememberLazyListState
import androidx.compose.foundation.shape.CircleShape
import androidx.compose.foundation.shape.RoundedCornerShape
import androidx.compose.material.icons.Icons
import androidx.compose.material.icons.automirrored.outlined.CallSplit
import androidx.compose.material.icons.outlined.ExpandLess
import androidx.compose.material.icons.outlined.ExpandMore
import androidx.compose.material.icons.outlined.History
import androidx.compose.material.icons.outlined.Search
import androidx.compose.material3.HorizontalDivider
import androidx.compose.material3.Icon
import androidx.compose.material3.IconButton
import androidx.compose.material3.LinearProgressIndicator
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.SnackbarHostState
import androidx.compose.material3.Surface
import androidx.compose.material3.Text
import androidx.compose.runtime.Composable
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.derivedStateOf
import androidx.compose.runtime.getValue
import androidx.compose.runtime.key
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.rememberCoroutineScope
import androidx.compose.runtime.saveable.rememberSaveable
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.graphics.vector.ImageVector
import androidx.compose.ui.platform.LocalFocusManager
import androidx.compose.ui.semantics.Role
import androidx.compose.ui.semantics.clearAndSetSemantics
import androidx.compose.ui.semantics.contentDescription
import androidx.compose.ui.semantics.heading
import androidx.compose.ui.semantics.selected
import androidx.compose.ui.semantics.semantics
import androidx.compose.ui.semantics.stateDescription
import androidx.compose.ui.text.font.FontWeight
import androidx.compose.ui.text.style.TextOverflow
import androidx.compose.ui.unit.Dp
import androidx.compose.ui.unit.dp
import androidx.compose.ui.unit.sp
import androidx.lifecycle.compose.collectAsStateWithLifecycle
import dev.cagents.mobile.android.data.CollapsedGroups
import dev.cagents.mobile.client.AgentAlerts
import dev.cagents.mobile.client.Ask
import dev.cagents.mobile.client.AttentionInbox
import dev.cagents.mobile.client.ChannelPlace
import dev.cagents.mobile.client.ConnectionState
import dev.cagents.mobile.client.FoundAgents
import dev.cagents.mobile.client.FoundChannel
import dev.cagents.mobile.client.FoundProject
import dev.cagents.mobile.client.HistoryQuery
import dev.cagents.mobile.client.HistoryResults
import dev.cagents.mobile.client.RowMark
import dev.cagents.mobile.client.RowState
import dev.cagents.mobile.client.SessionEntry
import dev.cagents.mobile.client.limitHeadline
import dev.cagents.mobile.client.placeOf
import dev.cagents.mobile.client.problemText
import dev.cagents.mobile.client.standingText
import dev.cagents.mobile.protocol.Activity
import dev.cagents.mobile.protocol.AgentStanding
import dev.cagents.mobile.protocol.Session
import dev.cagents.mobile.protocol.Surface as SessionSurface
import kotlinx.coroutines.launch

/** What the list shows of one computer. */
private class Listed(val on: OnComputer, val agents: MainViewModel.Agents, val collapsed: Set<String>, val found: FoundAgents)

/** A project in the list, on the computer that has it. */
private class ListedProject(val from: Listed, val found: FoundProject)

/**
 * Every computer's projects in one list, each computer's as its sidebar lists
 * them: a project's channels in the sidebar's order, then its sessions
 * outside every channel. Nothing moves as states change, and an empty project
 * or channel still shows, so the list reads as the desktop's does. The same
 * project of two computers stands together, and says whose each is. A row
 * says what the desktop's row says: whose mark leads it, its name and
 * worktree, and its most pressing state.
 *
 * Its search narrows it in place, each match still in its project and
 * channel, and what is searched for is found among the conversations the
 * computers keep too, beneath.
 */
@OptIn(ExperimentalLayoutApi::class)
@Composable
fun ProjectsScreen(
    app: AppViewModel,
    snackbar: SnackbarHostState,
    /** What is open beside the list. */
    selected: ChannelRoute?,
    /** Opens a place of a computer, by its [ChannelPlace] key, on a tab if given. */
    onOpen: (computer: String, place: String, tab: String?) -> Unit,
    /** Opens a session on its tab, wherever it is. */
    onOpenSession: (MainViewModel, session: String) -> Unit,
    /** Opens a channel a chat was just started in, on whichever computer that is. */
    onOpenStarted: (computer: String, place: String) -> Unit,
    /** Whether to start searching. */
    searchAsked: Boolean,
    onSearching: () -> Unit,
    /** Shows the conversations the computers keep, open or not. */
    onHistory: () -> Unit,
    /** Shows what to know or change of a computer. */
    onComputer: (String) -> Unit,
) {
    val all = everyComputer(app)
    val now = rememberNow()
    var newWork by rememberSaveable(stateSaver = NewWorkTarget.Saver) { mutableStateOf<NewWorkTarget?>(null) }
    val list = rememberLazyListState()
    ScrollToTopWhenAsked(Destination.Projects, list)
    val inFull by remember { derivedStateOf { list.atTop || list.endIsClear } }
    val finding = rememberSaveable(saver = Finding.Saver) { Finding() }
    var chosen by rememberSaveable(stateSaver = SavedChat.Saver) { mutableStateOf<SavedChat?>(null) }
    val focus = LocalFocusManager.current
    val scope = rememberCoroutineScope()
    LaunchedEffect(searchAsked) {
        if (searchAsked) {
            finding.open()
            onSearching()
        }
    }
    // On the computer used last, or else the first that can start one.
    val current by app.current.collectAsStateWithLifecycle()
    val startOn = all.filter { it.link.canStartChat }.let { able -> able.firstOrNull { it.id == current?.id } ?: able.firstOrNull() }
    val newChat = startOn?.vm?.takeIf { !finding.open }?.let { vm -> { newWork = NewWorkTarget.of(vm.projectToStartIn(), computer = vm.id) } }
    DestinationScaffold(
        Destination.Projects, all, snackbar, onComputer,
        onNewChat = newChat,
        newChatInFull = { inFull },
        actions = {
            IconButton(onClick = finding::open) { Icon(Icons.Outlined.Search, "Search") }
            if (all.any { it.link.history }) IconButton(onClick = onHistory) { Icon(Icons.Outlined.History, "Resume chat") }
        },
        bar = if (finding.open) ({ SearchBar(finding, list) }) else null,
    ) { padding ->
        // Before the list's early returns: a start under way stays in view if the projects go.
        newWork?.let { target ->
            // The channel shows the agent starting, and opens on its tab once it is listed.
            NewChatSheet(app, target, onChange = { newWork = it }, onStarted = onOpenStarted, onDismiss = { newWork = null })
        }
        val words = finding.words
        val listed = all.mapNotNull { on ->
            key(on.id) {
                val agents by on.vm.agents.collectAsStateWithLifecycle()
                val collapsed by on.vm.collapsed.collectAsStateWithLifecycle()
                val tree = agents?.tree
                val found = remember(tree, words) { tree?.let { FoundAgents.of(it, words) } }
                agents?.let { shown -> found?.let { Listed(on, shown, collapsed, it) } }
            }
        }
        if (listed.isNotEmpty() && listed.size == all.size && listed.all { it.agents.tree.isEmpty }) {
            EmptyState(
                DesktopMark.Folder,
                "No projects open",
                "Projects you open in cagents on your computer appear here, with their channels.",
                Modifier.padding(padding),
            )
            return@DestinationScaffold
        }
        if (listed.isEmpty() && notConnected(all)) {
            NotConnected("Your projects are listed once connected again.", Modifier.padding(padding))
            return@DestinationScaffold
        }
        val projects = remember(all, listed.map { it.found }, listed.map { it.agents }, listed.map { it.collapsed }) {
            besideNamesakes(listed.flatMap { one -> one.found.projects.map { ListedProject(one, it) } }) { it.found.project.name }
        }

        val seeking = words.isNotEmpty()
        val saved = all.filter { it.link.history }.map { on ->
            key(on.id) {
                val search = on.vm.foundHistory
                LookForSaved(search, words.takeIf { seeking }, on.link.live)
                val results by search.results.collectAsStateWithLifecycle()
                // What was found for other words would pass for what these find.
                FoundOn(on, search, if (on.link.live || !results.pending(HistoryQuery(words))) results else HistoryResults())
            }
        }
        val chats = remember(saved.map { it.results }, listed.map { it.found }) {
            val open = listed.associate { it.on.id to it.found.listed }
            SavedChats.of(saved.map { it.on.id to it.results }).let { found ->
                found.copy(chats = found.chats.filter { it.chat.session.orEmpty() !in open[it.computer].orEmpty() })
            }
        }
        chosen?.let { kept ->
            val on = all.firstOrNull { it.id == kept.computer }
            if (on == null) {
                LaunchedEffect(kept) { chosen = null }
            } else {
                SavedConversationSheet(
                    vm = on.vm,
                    conversation = saved.firstOrNull { it.on.id == on.id }?.results?.conversations?.firstOrNull { it.id == kept.chat.id } ?: kept.chat,
                    computer = on.name,
                    link = on.link,
                    running = { session -> listed.firstOrNull { it.on.id == on.id }?.agents?.tree?.placeOf(session) != null },
                    onOpen = {
                        chosen = null
                        onOpenSession(on.vm, it)
                    },
                    onDismiss = { chosen = null },
                )
            }
        }
        // The keyboard closes first, and so does what is open beside the list.
        BackHandler(enabled = finding.open && selected == null && !WindowInsets.isImeVisible) { finding.close(list) }
        if (seeking) AskForMore(list, chats, saved)

        val foundNone = listed.all { it.found.isEmpty }
        // Until all that was said is searched, nothing found yet isn't nothing to find.
        val nothingSaved = saved.all {
            it.on.link.live && it.results.failure == null && !it.results.pending(HistoryQuery(words)) &&
                it.results.unsearched == null && it.results.conversations.isEmpty()
        }
        val outside = listed.filter { it.found.elsewhere.isNotEmpty() }
        // Below the bars rather than scrolling under them, so a project's
        // header stays in sight while its rows scroll beneath it.
        Column(Modifier.fillMaxSize().padding(top = padding.calculateTopPadding()).consumeWindowInsets(padding).imePadding()) {
            LazyColumn(
                state = list,
                contentPadding = PaddingValues(bottom = padding.calculateBottomPadding() + if (newChat != null) NewChatRoom else 16.dp),
                modifier = Modifier.fillMaxWidth().weight(1f),
            ) {
                projects.forEach { one ->
                    val from = one.from
                    val on = from.on
                    val project = one.found.project
                    val rows = Rows(list, on, selected, now, onOpen, from.agents)
                    val projectKey = CollapsedGroups.projectKey(project.id)
                    // What matches shows wherever it is, whatever is collapsed.
                    val open = finding.active || projectKey !in from.collapsed
                    val headerKey = "project/${on.id}/${project.id}"
                    // Only the projects the computer named can take a new channel.
                    val starts = on.link.startWork && on.link.projects.orEmpty().any { it.id == project.id }
                    // The phone being offline is said once, above the list.
                    val away = all.size > 1 && on.standing.away && on.link.connection != ConnectionState.Offline
                    stickyHeader(key = headerKey, contentType = PROJECT) {
                        Of(on) {
                            ProjectHeader(
                                project.name.ifBlank { "Untitled project" },
                                open,
                                project.mark(rows.dismissed),
                                list,
                                headerKey,
                                computer = if (away) on.name else on.vm.tellingApart(project.name.ifBlank { "Untitled project" }),
                                away = away,
                                onToggle = if (finding.active) null else ({ on.vm.toggleCollapsed(projectKey) }),
                                onNew = if (starts) ({ newWork = NewWorkTarget.of(project.id, computer = on.id) }) else null,
                                modifier = Modifier.animateItem(),
                            )
                        }
                    }
                    if (!open) return@forEach
                    if (project.channels.isEmpty() && project.loose.isEmpty()) {
                        item(key = "empty/${on.id}/${project.id}", contentType = "empty") {
                            Text(
                                "No channels",
                                style = MaterialTheme.typography.bodyMedium,
                                color = MaterialTheme.colorScheme.onSurfaceVariant,
                                modifier = Modifier
                                    .animateItem()
                                    .fillMaxWidth()
                                    .heightIn(min = 40.dp)
                                    .clearOfSides()
                                    .padding(start = titleStart(1), top = 10.dp),
                            )
                        }
                    }
                    one.found.channels.forEach { channelRow(rows, it) }
                    one.found.loose.forEach { sessionRows(rows, it) }
                }
                outside.forEach { one ->
                    val rows = Rows(list, one.on, selected, now, onOpen, one.agents)
                    val key = "elsewhere/${one.on.id}"
                    stickyHeader(key = key, contentType = PROJECT) {
                        ProjectHeader(
                            "Outside projects", open = null, RowMark.None, list, key,
                            computer = one.on.name.takeIf { all.size > 1 },
                            onToggle = null,
                            modifier = Modifier.animateItem(),
                        )
                    }
                    one.found.elsewhere.forEach { sessionRows(rows, it) }
                }
                if (seeking && foundNone && nothingSaved) {
                    item(key = "none", contentType = "none") { NothingFound(words, withSaved = saved.isNotEmpty()) }
                } else if (seeking && saved.isNotEmpty()) {
                    if (foundNone) item(key = "none-open", contentType = "note") { FindNote("Nothing open matches “$words”.") }
                    stickyHeader(key = "saved", contentType = PROJECT) {
                        Column {
                            ProjectHeader("Saved chats", open = null, RowMark.None, list, "saved", onToggle = null)
                            // In a place of its own, so the rows don't move as each search starts and ends.
                            Box(Modifier.fillMaxWidth().background(MaterialTheme.colorScheme.surface).heightIn(min = 4.dp)) {
                                if (saved.any { it.results.searching || it.results.reading }) LinearProgressIndicator(Modifier.fillMaxWidth())
                            }
                        }
                    }
                    val several = listed.sumOf { it.agents.tree.projects.size } > 1
                    savedConversations(
                        words, saved, chats,
                        place = { placeOf(it, all, several) },
                        now = now,
                        onChoose = { asked ->
                            focus.clearFocus()
                            val vm = all.firstOrNull { it.id == asked.computer }?.vm
                            if (vm != null) scope.launch { vm.openFor(asked.chat)?.let { onOpenSession(vm, it) } ?: run { chosen = asked } }
                        },
                    )
                }
                if (seeking) withoutHistory(all)?.let { item(key = "outdated", contentType = "note") { FindNote(it) } }
                unreached(all, onComputer)
            }
        }
    }
}

/** Says that nothing matches. */
@Composable
private fun NothingFound(words: String, withSaved: Boolean) {
    EmptyState(
        Icons.Outlined.Search,
        "Nothing matches “$words”",
        if (withSaved) "Searched your open projects and their saved chats." else "Searched your open projects.",
    )
}

/** The content type of a project's header, which stays pinned while its rows scroll beneath it. */
private const val PROJECT = "project"

/** What every row of one computer's shares. */
private class Rows(
    val list: LazyListState,
    val on: OnComputer,
    private val open: ChannelRoute?,
    val now: Long,
    private val onOpen: (computer: String, place: String, tab: String?) -> Unit,
    agents: MainViewModel.Agents,
) {
    val changes: Int = agents.computerChanges

    /** The problems the person cleared in Attention, which rows don't mark. */
    val dismissed: Set<String> = agents.dismissed

    /** A row's key in the list, where another computer may have a [place] of the same key. */
    fun key(place: String): String = "${on.id}/$place"
    fun isOpen(place: String): Boolean = open?.computer == on.id && open.place == place
    fun open(place: String, tab: String?) = onOpen(on.id, place, tab)
}

/** Where a row's mark starts at [level]: under the title of the level above. */
private fun indent(level: Int): Dp = 16.dp + 36.dp * (level - 1).coerceAtLeast(0)

/** Where a row's title starts at [level], past its mark. */
private fun titleStart(level: Int): Dp = indent(level) + 36.dp

/** A channel's row, which opens the channel with its sessions as tabs; then those of them that were looked for. */
private fun LazyListScope.channelRow(rows: Rows, found: FoundChannel) {
    val channel = found.channel
    val place = ChannelPlace.channelKey(channel.id)
    val key = rows.key(place)
    item(key = key, contentType = "row") {
        val mark = channel.mark(rows.dismissed)
        val sessions = channel.entries.flatMap { listOf(it.session) + it.agents }
        MarkAlertSeen(rows.list, key, mark.about?.let(AgentAlerts::seenKey), rows.changes, rows.on.vm::alertSeen, PROJECT)
        Of(rows.on) {
            SidebarRow(
                title = channel.title.ifBlank { "New channel" },
                kind = "channel",
                lead = { LeadMark(mark.lead, mark.live, fallback = DesktopMark.Channel) },
                worktree = channel.worktree,
                mark = mark,
                level = 1,
                selected = rows.isOpen(place),
                extra = listOfNotNull(if (sessions.isEmpty()) "empty" else members(sessions), lastActive(sessions, rows.now)),
                onClick = { rows.open(place, found.only?.id) },
                onClickLabel = "Open channel",
                modifier = Modifier.animateItem().then(returnFocusTo(place, rows.on.id)),
            )
        }
    }
    found.tabs.forEach { sessionRow(rows, place, it, within = "in the channel above") }
}

/**
 * Who is in a channel, for TalkBack, as the desktop's tooltip names its
 * members: "Claude Code, working; Codex, idle; Terminal". Ended sessions
 * are counted after them.
 */
private fun members(sessions: List<Session>): String {
    val (live, ended) = sessions.partition { !it.exited }
    val named = live.map { session ->
        val who = session.providerLabel?.takeIf { it.isNotBlank() } ?: if (session.provider.isNullOrBlank()) "Terminal" else sessionTitle(session)
        "$who, ${stateText(session).replaceFirstChar { it.lowercase() }}"
    }
    return (named + listOfNotNull(ended.size.takeIf { it > 0 }?.let { if (it == 1) "1 ended" else "$it ended" })).joinToString("; ")
}

/**
 * The row of [entry]'s session, outside every channel, which opens it with
 * the agents it started as tabs; then theirs, a level deeper, each opening
 * on its own tab.
 */
private fun LazyListScope.sessionRows(rows: Rows, entry: SessionEntry) {
    val place = ChannelPlace.sessionKey(entry.session.id)
    sessionRow(rows, place, entry.session)
    entry.agents.forEach { sessionRow(rows, place, it, within = "agent started by the chat above") }
}

/** A session's row, which opens [place] on it; a level deeper when it is [within] the row above, as that says for TalkBack. */
private fun LazyListScope.sessionRow(rows: Rows, place: String, session: Session, within: String? = null) {
    val nested = within != null
    val key = rows.key(if (nested) "$place/${session.id}" else place)
    item(key = key, contentType = "row") {
        val state = RowMark.stateOf(session, rows.dismissed)
        MarkAlertSeen(rows.list, key, AgentAlerts.seenKey(session), rows.changes, rows.on.vm::alertSeen, PROJECT)
        Of(rows.on) {
            SidebarRow(
                title = sessionTitle(session),
                kind = within,
                lead = { LeadMark(session, live = 1, fallback = DesktopMark.Agent) },
                worktree = session.worktree,
                mark = RowMark(state, about = session, lead = session, live = if (session.exited) 0 else 1),
                level = if (nested) 2 else 1,
                selected = !nested && rows.isOpen(place),
                extra = listOfNotNull(
                    sessionName(session).besideIt(session.providerLabel),
                    if (session.exited) "ended" else null,
                    openNote(session),
                    spokenAge(session.activeAt, rows.now)?.let { "active $it" },
                ),
                dimmed = session.exited,
                onClick = { rows.open(place, session.id) },
                onClickLabel = "Open",
                modifier = Modifier.animateItem().then(if (nested) Modifier else returnFocusTo(place, rows.on.id)),
            )
        }
    }
}

/** Why a session's row doesn't open it, when it doesn't. */
private fun openNote(session: Session): String? = when {
    session.watchable || session.terminalWatchable -> null
    session.surface == SessionSurface.Terminal -> "in a terminal, open it on the computer"
    else -> "open it on the computer"
}

/** When the newest of [sessions] was last active, as TalkBack says it. */
private fun lastActive(sessions: List<Session>, now: Long): String? =
    sessions.mapNotNull { it.activeAt }.maxOrNull()?.let { spokenAge(it, now) }?.let { "active $it" }

/**
 * A project's header, kept at the top while its rows scroll beneath it, with
 * an edge once they do. Tapping it collapses or expands the project, with
 * [onToggle]; collapsed, it still says how many sessions run in it and marks
 * what in it is most pressing. Its plus, as on the desktop, starts a new channel.
 */
@Composable
private fun ProjectHeader(
    title: String,
    open: Boolean?,
    mark: RowMark,
    list: LazyListState,
    key: String,
    /** Whose the project is, where that isn't plain or the computer is [away]. */
    computer: String? = null,
    /** Whether its computer can't be reached, so what shows of it is as it last was. */
    away: Boolean = false,
    onToggle: (() -> Unit)?,
    /** Opens the New chat sheet for the project, when work can start from the phone. */
    onNew: (() -> Unit)? = null,
    modifier: Modifier = Modifier,
) {
    val shown = mark.state?.takeIf { open == false }
    // What its rows would show on their marks, together.
    val live = mark.live.takeIf { open == false && it > 0 }
    val pinned by remember(list, key) {
        derivedStateOf { list.canScrollBackward && list.layoutInfo.visibleItemsInfo.any { it.key == key && it.offset <= 0 } }
    }
    Surface(color = MaterialTheme.colorScheme.surface, modifier = modifier) {
        Column {
            Row(
                Modifier
                    .fillMaxWidth()
                    .then(
                        if (onToggle != null) {
                            Modifier.clickable(onClickLabel = if (open == true) "Collapse" else "Expand", role = Role.Button, onClick = onToggle)
                        } else {
                            Modifier
                        },
                    )
                    .heightIn(min = 52.dp)
                    .clearOfSides()
                    .padding(start = 16.dp, end = 4.dp, top = 4.dp)
                    // The header reads as one heading; its New channel button stays its own control.
                    .semantics(mergeDescendants = true) {
                        contentDescription = listOfNotNull(
                            title,
                            computer?.let { "on $it" },
                            if (away) "can’t be reached" else null,
                            live?.let { if (it == 1) "1 chat or terminal running" else "$it chats and terminals running" },
                            shown?.let(::rowStateLabel),
                        ).joinToString(", ")
                        heading()
                        if (onToggle != null) stateDescription = if (open == true) "Expanded" else "Collapsed"
                    },
                verticalAlignment = Alignment.CenterVertically,
            ) {
                // Sessions outside every project have no folder, but their title lines up with the others'.
                Box(Modifier.size(24.dp)) {
                    if (open != null) Icon(DesktopMark.Folder, null, Modifier.size(24.dp), tint = MaterialTheme.colorScheme.onSurfaceVariant)
                }
                Spacer(Modifier.width(12.dp))
                Column(Modifier.weight(1f).padding(vertical = if (computer == null) 14.dp else 6.dp).clearAndSetSemantics {}) {
                    Text(
                        title,
                        style = MaterialTheme.typography.titleSmall,
                        fontWeight = FontWeight.SemiBold,
                        maxLines = 1,
                        overflow = TextOverflow.Ellipsis,
                    )
                    computer?.let {
                        Text(
                            if (away) "$it can’t be reached" else it,
                            style = MaterialTheme.typography.labelMedium,
                            color = MaterialTheme.colorScheme.onSurfaceVariant,
                            maxLines = 1,
                            overflow = TextOverflow.Ellipsis,
                        )
                    }
                }
                live?.let {
                    Text(
                        "$it",
                        style = MaterialTheme.typography.labelMedium,
                        color = MaterialTheme.colorScheme.onSurfaceVariant,
                        modifier = Modifier.padding(horizontal = 8.dp).clearAndSetSemantics {},
                    )
                }
                shown?.let { Box(Modifier.clearAndSetSemantics {}) { RowStateMark(it) } }
                if (onNew != null) {
                    IconButton(onClick = onNew) {
                        Icon(DesktopMark.Plus, "New channel in $title", Modifier.size(20.dp), tint = MaterialTheme.colorScheme.onSurfaceVariant)
                    }
                }
                if (onToggle != null) {
                    Icon(
                        if (open == true) Icons.Outlined.ExpandLess else Icons.Outlined.ExpandMore,
                        null,
                        Modifier.padding(12.dp).size(24.dp),
                        tint = MaterialTheme.colorScheme.onSurfaceVariant,
                    )
                }
            }
            if (pinned) HorizontalDivider(color = MaterialTheme.colorScheme.outlineVariant)
        }
    }
}

/**
 * A row's leading mark, as the desktop's sidebar draws it: [lead]'s
 * provider's mark, a terminal's glyph for a plain terminal, else
 * [fallback]; with how many sessions are live on it when there are several.
 */
@Composable
private fun LeadMark(lead: Session?, live: Int, fallback: ImageVector) {
    Box(Modifier.size(24.dp), contentAlignment = Alignment.Center) {
        when {
            lead != null && hasProviderMark(lead.provider) -> ProviderMark(lead.provider, 18.dp)
            else -> Icon(
                if (lead != null && lead.provider.isNullOrBlank()) DesktopMark.Terminal else fallback,
                null,
                Modifier.size(20.dp),
                tint = MaterialTheme.colorScheme.onSurfaceVariant,
            )
        }
        if (live > 1) {
            Box(
                Modifier
                    .align(Alignment.BottomEnd)
                    .offset(x = 6.dp, y = 5.dp)
                    .sizeIn(minWidth = 14.dp, minHeight = 14.dp)
                    .background(MaterialTheme.colorScheme.surfaceContainerHighest, CircleShape)
                    .border(1.5.dp, MaterialTheme.colorScheme.surface, CircleShape)
                    .padding(horizontal = 3.dp),
                contentAlignment = Alignment.Center,
            ) {
                Text(
                    if (live > 9) "9+" else "$live",
                    style = MaterialTheme.typography.labelSmall.copy(fontSize = 9.sp, lineHeight = 10.sp),
                    color = MaterialTheme.colorScheme.onSurfaceVariant,
                )
            }
        }
    }
}

/**
 * One row of the sidebar: [lead], the title and its worktree, and the
 * state's mark at its end, as the desktop's sidebar draws it. What a state
 * that needs the person is about, the request or the failure, is said to
 * TalkBack with [extra]; the row opens it.
 */
@Composable
private fun SidebarRow(
    title: String,
    kind: String?,
    lead: @Composable () -> Unit,
    worktree: String?,
    mark: RowMark,
    level: Int,
    selected: Boolean,
    extra: List<String>,
    onClick: () -> Unit,
    onClickLabel: String,
    modifier: Modifier = Modifier,
    dimmed: Boolean = false,
) {
    val failed = mark.state == RowState.Failed
    val limited = mark.state == RowState.Limited || mark.state == RowState.UsageWait
    val about = mark.about.takeIf { mark.needsYou || limited }
    // Only a limit says when, which takes the time.
    val clock = if (about?.limit != null && (failed || limited)) rememberLocalClock() else null
    val stopped = about?.let { clock?.let { now -> if (limited) limitHeadline(it, now) else problemText(it, now) } }
    val detail = (stopped ?: about?.let { if (failed) it.failure else askText(it) })?.takeIf { it.isNotBlank() }
    Row(
        modifier
            .fillMaxWidth()
            .clickable(onClickLabel = onClickLabel, onClick = onClick)
            // One description for the row, title first: a merged child's own
            // description would be read in place of the title.
            .clearAndSetSemantics {
                contentDescription = listOfNotNull(
                    title,
                    kind,
                    worktree?.let { "worktree $it" },
                    // A limit says so itself, and until when.
                    mark.state?.takeUnless { limited }?.let(::rowStateLabel),
                    detail?.let { if (failed) "problem: $it" else it },
                ).plus(extra).joinToString(", ")
                this.selected = selected
            }
            .background(if (selected) MaterialTheme.colorScheme.secondaryContainer else MaterialTheme.colorScheme.surface)
            .heightIn(min = 48.dp)
            .clearOfSides()
            .padding(start = indent(level), end = 16.dp, top = 6.dp, bottom = 6.dp),
        verticalAlignment = Alignment.CenterVertically,
    ) {
        lead()
        Spacer(Modifier.width(12.dp))
        Column(Modifier.weight(1f)) {
            Row(verticalAlignment = Alignment.CenterVertically, horizontalArrangement = Arrangement.spacedBy(8.dp)) {
                Text(
                    title,
                    maxLines = 1,
                    overflow = TextOverflow.Ellipsis,
                    style = MaterialTheme.typography.bodyLarge,
                    color = if (dimmed) MaterialTheme.colorScheme.onSurfaceVariant else MaterialTheme.colorScheme.onSurface,
                    modifier = Modifier.weight(1f, fill = false),
                )
                worktree?.let { WorktreeChip(it) }
            }
        }
        mark.state?.let {
            Spacer(Modifier.width(8.dp))
            RowStateMark(it)
        }
    }
}

/** The linked worktree a channel or session works in, by its branch. */
@Composable
fun WorktreeChip(name: String) {
    Surface(
        color = MaterialTheme.colorScheme.secondaryContainer,
        contentColor = MaterialTheme.colorScheme.onSecondaryContainer,
        shape = RoundedCornerShape(6.dp),
    ) {
        Row(Modifier.padding(horizontal = 6.dp, vertical = 2.dp), verticalAlignment = Alignment.CenterVertically) {
            Icon(Icons.AutoMirrored.Outlined.CallSplit, null, Modifier.size(14.dp))
            Spacer(Modifier.width(4.dp))
            Text(name, style = MaterialTheme.typography.labelMedium, maxLines = 1, overflow = TextOverflow.Ellipsis)
        }
    }
}

/** What a session is doing, in words: the state isn't carried by colour or mark alone. */
fun stateText(session: Session): String = when {
    session.exited -> "Exited"
    session.activity == Activity.Waiting -> when (AttentionInbox.askOf(session)) {
        Ask.Approval -> "Needs your approval"
        Ask.Question -> "Asks you a question"
        Ask.Plan -> "Plan to review"
        Ask.Consent -> "Asks for your consent"
        else -> "Waiting for you"
    }
    session.standing == AgentStanding.Limited && session.limit?.goesOn == true -> "Waiting for usage"
    else -> standingText(session.standing, session.background) ?: activityText(session.activity)
}

private fun activityText(activity: Activity): String = when (activity) {
    Activity.Working -> "Working"
    Activity.Idle -> "Idle"
    else -> "Unknown state"
}

/**
 * What a waiting session asks, in a line: the request itself when the
 * computer says it, such as "Approve Bash: cargo test", else what kind.
 */
fun askText(session: Session): String {
    val summary = session.request?.summary?.takeIf { it.isNotBlank() } ?: return session.savedRequest ?: stateText(session)
    return if (AttentionInbox.askOf(session) == Ask.Approval) "Approve $summary" else summary
}

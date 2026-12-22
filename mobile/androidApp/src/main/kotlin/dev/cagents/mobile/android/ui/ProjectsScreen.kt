package dev.cagents.mobile.android.ui

import androidx.activity.compose.BackHandler
import androidx.compose.foundation.background
import androidx.compose.foundation.border
import androidx.compose.foundation.clickable
import androidx.compose.foundation.interaction.collectIsDraggedAsState
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.PaddingValues
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.Spacer
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.heightIn
import androidx.compose.foundation.layout.imePadding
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
import androidx.compose.material.icons.outlined.Search
import androidx.compose.material.icons.outlined.SearchOff
import androidx.compose.material3.HorizontalDivider
import androidx.compose.material3.Icon
import androidx.compose.material3.IconButton
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.SnackbarHostState
import androidx.compose.material3.Surface
import androidx.compose.material3.Text
import androidx.compose.material3.TextButton
import androidx.compose.runtime.Composable
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.derivedStateOf
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.saveable.rememberSaveable
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.graphics.vector.ImageVector
import androidx.compose.ui.platform.LocalSoftwareKeyboardController
import androidx.compose.ui.semantics.LiveRegionMode
import androidx.compose.ui.semantics.Role
import androidx.compose.ui.semantics.clearAndSetSemantics
import androidx.compose.ui.semantics.contentDescription
import androidx.compose.ui.semantics.heading
import androidx.compose.ui.semantics.liveRegion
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
import dev.cagents.mobile.client.AgentMatches
import dev.cagents.mobile.client.AgentSearch
import dev.cagents.mobile.client.Ask
import dev.cagents.mobile.client.AttentionInbox
import dev.cagents.mobile.client.ChannelGroup
import dev.cagents.mobile.client.ChannelPlace
import dev.cagents.mobile.client.RowMark
import dev.cagents.mobile.client.RowState
import dev.cagents.mobile.client.SessionEntry
import dev.cagents.mobile.client.SessionMatch
import dev.cagents.mobile.client.computerName
import dev.cagents.mobile.protocol.Activity
import dev.cagents.mobile.protocol.Session
import dev.cagents.mobile.protocol.Surface as SessionSurface

/**
 * The computer's projects, as its sidebar lists them: each project's
 * channels in the sidebar's order, then its sessions outside every channel.
 * Nothing moves as states change, and an empty project or channel still
 * shows, so the list reads as the desktop's does. A row says what the
 * desktop's row says (whose mark leads it, its name and worktree, its most
 * pressing state) and, only when that state needs the person, why, beneath
 * its title: the phone has no hover card to say it.
 */
@Composable
fun ProjectsScreen(
    vm: MainViewModel,
    snackbar: SnackbarHostState,
    /** The place open beside the list, by its [ChannelPlace] key. */
    selected: String?,
    /** Opens a place, by its [ChannelPlace] key, on a tab if given. */
    onOpen: (place: String, tab: String?) -> Unit,
    onSettings: () -> Unit,
) {
    val agents by vm.agents.collectAsStateWithLifecycle()
    val collapsed by vm.collapsed.collectAsStateWithLifecycle()
    val settings by vm.settings.collectAsStateWithLifecycle()
    val now = rememberNow()
    var newWork by rememberSaveable(stateSaver = NewWorkTarget.Saver) { mutableStateOf<NewWorkTarget?>(null) }
    val frame by vm.link.collectAsStateWithLifecycle()
    val search = rememberListSearch()
    val asked = search.asked
    val matches = remember(asked, agents) { agents?.let { asked.find(it.tree, it.dismissed) } }
    val present = remember(agents) { agents?.let { AgentSearch().find(it.tree, it.dismissed).counts.keys }.orEmpty() }
    // What was found and opened beside the list closes before the search it was found by.
    BackHandler(enabled = search.isOpen && selected == null, onBack = search::close)
    DestinationScaffold(
        "Projects", vm, snackbar, onSettings,
        onNewChat = ({ newWork = NewWorkTarget.of(vm.projectToStartIn()) }).takeIf { frame.canStartChat && !search.isOpen },
        actions = {
            if (agents?.tree?.isEmpty == false) {
                IconButton(onClick = search::open) { Icon(Icons.Outlined.Search, "Search and filter") }
            }
        },
        bar = if (search.isOpen) ({ ListSearchBar(search, present, matches?.counts.orEmpty()) }) else null,
    ) { link, padding ->
        // Before the list's early returns: a start under way stays in view if the projects go.
        newWork?.let { target ->
            NewWorkSheet(
                vm,
                target,
                // The channel shows the agent starting, and opens on its tab once it is listed.
                onStarted = { onOpen(ChannelPlace.channelKey(it.channel), null) },
                onDismiss = { newWork = null },
            )
        }
        val shown = agents ?: return@DestinationScaffold
        val tree = shown.tree
        if (tree.isEmpty) {
            EmptyState(
                DesktopMark.Folder,
                "No projects open",
                "Projects you open in cagents on the computer appear here, with their channels.",
                Modifier.padding(padding),
            )
            return@DestinationScaffold
        }
        // Only the projects the computer named can take a new channel.
        val startable = if (link.startWork) link.projects.orEmpty().mapTo(HashSet()) { it.id } else emptySet()
        val list = rememberLazyListState()
        val rows = Rows(list, selected, now, onOpen, shown.computerChanges, vm::alertSeen, shown.dismissed)
        if (search.isOpen && asked.active && matches != null) {
            Found(matches, search, asked, padding) { found -> rows.on(found) }
            return@DestinationScaffold
        }
        LazyColumn(
            state = list,
            contentPadding = PaddingValues(bottom = padding.calculateBottomPadding() + if (link.canStartChat && !search.isOpen) NewChatRoom else 16.dp),
            // Below the bars rather than scrolling under them, so a project's
            // header stays in sight while its rows scroll beneath it.
            modifier = Modifier.fillMaxSize().padding(top = padding.calculateTopPadding()),
        ) {
            if (!link.sidebar) {
                item(key = "update", contentType = "notice") {
                    Notice(
                        "Channels and worktrees show here once cagents on " +
                            "${computerName(settings.name, link.host, settings.host).ifBlank { "the computer" }} is updated. " +
                            "Until then sessions are listed by project.",
                    )
                }
            }
            tree.projects.forEach { project ->
                val projectKey = CollapsedGroups.projectKey(project.id)
                val open = projectKey !in collapsed
                val headerKey = "project/${project.id}"
                stickyHeader(key = headerKey, contentType = PROJECT) {
                    ProjectHeader(
                        project.name.ifBlank { "Untitled project" },
                        open,
                        project.mark(rows.dismissed),
                        list,
                        headerKey,
                        onToggle = { vm.toggleCollapsed(projectKey) },
                        onNew = if (project.id in startable) ({ newWork = NewWorkTarget.of(project.id) }) else null,
                        modifier = Modifier.animateItem(),
                    )
                }
                if (!open) return@forEach
                if (project.channels.isEmpty() && project.loose.isEmpty()) {
                    item(key = "empty/${project.id}", contentType = "empty") {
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
                project.channels.forEach { channelRow(rows, it) }
                project.loose.forEach { sessionRows(rows, it) }
            }
            if (tree.elsewhere.isNotEmpty()) {
                stickyHeader(key = "elsewhere", contentType = PROJECT) {
                    ProjectHeader("Outside projects", open = null, RowMark.None, list, "elsewhere", onToggle = null, modifier = Modifier.animateItem())
                }
                tree.elsewhere.forEach { sessionRows(rows, it) }
            }
        }
    }
}

/** The content type of a project's header, which stays pinned while its rows scroll beneath it. */
private const val PROJECT = "project"

/** What every row of the list shares. */
private class Rows(
    val list: LazyListState,
    val selected: String?,
    val now: Long,
    val onOpen: (place: String, tab: String?) -> Unit,
    val changes: Int,
    val onSeen: (String, Int) -> Unit,
    /** The problems the person cleared in Attention, which rows don't mark. */
    val dismissed: Set<String>,
) {
    /** The same rows, on another list. */
    fun on(list: LazyListState) = Rows(list, selected, now, onOpen, changes, onSeen, dismissed)
}

/**
 * What [asked] found, each under its project and channel. Every project is
 * open, whatever is collapsed in the whole list, so nothing found is hidden.
 */
@Composable
private fun Found(matches: AgentMatches, search: ListSearch, asked: AgentSearch, padding: PaddingValues, rowsOn: (LazyListState) -> Rows) {
    if (matches.isEmpty) {
        EmptyState(
            Icons.Outlined.SearchOff,
            "No matches",
            nothingFound(asked),
            Modifier.padding(padding).imePadding().semantics { liveRegion = LiveRegionMode.Polite },
        ) {
            if (asked.states.isNotEmpty()) {
                TextButton(onClick = search::clearStates) { Text("Clear filters") }
            } else {
                TextButton(onClick = search::clearWords) { Text("Clear words") }
            }
        }
        return
    }
    val list = rememberLazyListState()
    val rows = rowsOn(list)
    // What was found for other words is read from its top, but coming back to the same is not.
    var read by rememberSaveable { mutableStateOf<String?>(null) }
    val now = "${asked.states.sorted()} ${asked.query}"
    LaunchedEffect(now) {
        if (read != now) list.scrollToItem(0)
        read = now
    }
    // Reading what was found needs the room the keyboard takes.
    val keyboard = LocalSoftwareKeyboardController.current
    val dragged by list.interactionSource.collectIsDraggedAsState()
    LaunchedEffect(dragged) { if (dragged) keyboard?.hide() }
    LazyColumn(
        state = list,
        contentPadding = PaddingValues(bottom = padding.calculateBottomPadding() + 16.dp),
        modifier = Modifier.fillMaxSize().padding(top = padding.calculateTopPadding()),
    ) {
        matches.projects.forEach { (project, channels, loose) ->
            val key = "project/${project.id}"
            stickyHeader(key = key, contentType = PROJECT) {
                ProjectHeader(project.name.ifBlank { "Untitled project" }, open = null, RowMark.None, list, key, onToggle = null, modifier = Modifier.animateItem(), folder = true)
            }
            channels.forEach { (channel, sessions) ->
                channelRow(rows, channel)
                sessions.forEach { sessionRow(rows, ChannelPlace.channelKey(channel.id), it, nested = true, kind = "in the channel above") }
            }
            loose.forEach { foundRows(rows, it) }
        }
        if (matches.elsewhere.isNotEmpty()) {
            stickyHeader(key = "elsewhere", contentType = PROJECT) {
                ProjectHeader("Outside projects", open = null, RowMark.None, list, "elsewhere", onToggle = null, modifier = Modifier.animateItem())
            }
            matches.elsewhere.forEach { foundRows(rows, it) }
        }
    }
}

private fun LazyListScope.foundRows(rows: Rows, match: SessionMatch) {
    val place = ChannelPlace.sessionKey(match.session.id)
    sessionRow(rows, place, match.session, nested = false, kind = if (match.found) null else "started the agent below", aside = !match.found)
    match.agents.forEach { sessionRow(rows, place, it, nested = true, kind = STARTED_ABOVE) }
}

/** Where a row's mark starts at [level]: under the title of the level above. */
private fun indent(level: Int): Dp = 16.dp + 36.dp * (level - 1).coerceAtLeast(0)

/** Where a row's title starts at [level], past its mark. */
private fun titleStart(level: Int): Dp = indent(level) + 36.dp

/** A channel's row, which opens the channel with its sessions as tabs. */
private fun LazyListScope.channelRow(rows: Rows, channel: ChannelGroup) {
    val key = ChannelPlace.channelKey(channel.id)
    item(key = key, contentType = "row") {
        val mark = channel.mark(rows.dismissed)
        val sessions = channel.entries.flatMap { listOf(it.session) + it.agents }
        MarkAlertSeen(rows.list, key, mark.about?.let(AgentAlerts::seenKey), rows.changes, rows.onSeen, PROJECT)
        SidebarRow(
            title = channel.title.ifBlank { "New channel" },
            kind = "channel",
            lead = { LeadMark(mark.lead, mark.live, fallback = DesktopMark.Channel) },
            worktree = channel.worktree,
            mark = mark,
            level = 1,
            selected = rows.selected == key,
            extra = listOfNotNull(if (sessions.isEmpty()) "empty" else members(sessions), lastActive(sessions, rows.now)),
            onClick = { rows.onOpen(key, null) },
            onClickLabel = "Open channel",
            focusFor = key,
            modifier = Modifier.animateItem(),
        )
    }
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
        "$who, ${activityLabel(session.activity, exited = false).lowercase()}"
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
    sessionRow(rows, place, entry.session, nested = false)
    entry.agents.forEach { sessionRow(rows, place, it, nested = true, kind = STARTED_ABOVE) }
}

private const val STARTED_ABOVE = "agent started by the session above"

private fun LazyListScope.sessionRow(
    rows: Rows,
    place: String,
    session: Session,
    nested: Boolean,
    /** What it is to the rows around it, for TalkBack. */
    kind: String? = null,
    /** Listed for what is beneath it rather than for itself. */
    aside: Boolean = false,
) {
    val key = if (nested) "$place/${session.id}" else place
    item(key = key, contentType = "row") {
        val state = RowMark.stateOf(session, rows.dismissed)
        MarkAlertSeen(rows.list, key, AgentAlerts.seenKey(session), rows.changes, rows.onSeen, PROJECT)
        SidebarRow(
            title = sessionTitle(session),
            kind = kind,
            lead = { LeadMark(session, live = 1, fallback = DesktopMark.Agent) },
            worktree = session.worktree,
            mark = RowMark(state, about = session, lead = session, live = if (session.exited) 0 else 1),
            level = if (nested) 2 else 1,
            selected = !nested && rows.selected == place,
            extra = listOfNotNull(
                sessionName(session).besideIt(session.providerLabel),
                if (session.exited) "ended" else null,
                openNote(session),
                spokenAge(session.activeAt, rows.now)?.let { "active $it" },
            ),
            dimmed = session.exited || aside,
            onClick = { rows.onOpen(place, session.id) },
            onClickLabel = "Open",
            focusFor = if (nested) null else place,
            modifier = Modifier.animateItem(),
        )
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
 * an edge once they do. Tapping it collapses or expands the project, when
 * [open] isn't null; collapsed, it still marks what in it is most pressing,
 * as the desktop's does. Its plus, as on the desktop, starts a new channel.
 */
@Composable
private fun ProjectHeader(
    title: String,
    open: Boolean?,
    mark: RowMark,
    list: LazyListState,
    key: String,
    onToggle: (() -> Unit)?,
    /** Opens the New chat sheet for the project, when work can start from the phone. */
    onNew: (() -> Unit)? = null,
    modifier: Modifier = Modifier,
    /** Whether it is a project's, not that of the sessions outside every one. */
    folder: Boolean = open != null,
) {
    val shown = mark.state?.takeIf { open == false }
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
                        contentDescription = listOfNotNull(title, shown?.let(::rowStateLabel)).joinToString(", ")
                        heading()
                        if (open != null) stateDescription = if (open) "Expanded" else "Collapsed"
                    },
                verticalAlignment = Alignment.CenterVertically,
            ) {
                // Sessions outside every project have no folder, but their title lines up with the others'.
                Box(Modifier.size(24.dp)) {
                    if (folder) Icon(DesktopMark.Folder, null, Modifier.size(24.dp), tint = MaterialTheme.colorScheme.onSurfaceVariant)
                }
                Spacer(Modifier.width(12.dp))
                Text(
                    title,
                    style = MaterialTheme.typography.titleSmall,
                    fontWeight = FontWeight.SemiBold,
                    maxLines = 1,
                    overflow = TextOverflow.Ellipsis,
                    modifier = Modifier.weight(1f).padding(vertical = 14.dp).clearAndSetSemantics {},
                )
                shown?.let { Box(Modifier.clearAndSetSemantics {}) { RowStateMark(it) } }
                if (onNew != null) {
                    IconButton(onClick = onNew) {
                        Icon(DesktopMark.Plus, "New channel in $title", Modifier.size(20.dp), tint = MaterialTheme.colorScheme.onSurfaceVariant)
                    }
                }
                if (open != null) {
                    Icon(
                        if (open) Icons.Outlined.ExpandLess else Icons.Outlined.ExpandMore,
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
    focusFor: String?,
    modifier: Modifier = Modifier,
    dimmed: Boolean = false,
) {
    val about = mark.about.takeIf { mark.needsYou }
    val failed = mark.state == RowState.Failed
    val detail = about?.let { if (failed) it.failure else askText(it) }?.takeIf { it.isNotBlank() }
    Row(
        modifier
            .fillMaxWidth()
            .then(focusFor?.let { returnFocusTo(it) } ?: Modifier)
            .clickable(onClickLabel = onClickLabel, onClick = onClick)
            // One description for the row, title first: a merged child's own
            // description would be read in place of the title.
            .clearAndSetSemantics {
                contentDescription = listOfNotNull(
                    title,
                    kind,
                    worktree?.let { "worktree $it" },
                    mark.state?.let(::rowStateLabel),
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
    session.activity == Activity.Working -> "Working"
    session.activity == Activity.Waiting -> when (AttentionInbox.askOf(session)) {
        Ask.Approval -> "Needs your approval"
        Ask.Question -> "Asks you a question"
        Ask.Plan -> "Plan to review"
        Ask.Consent -> "Asks for your consent"
        else -> "Waiting for you"
    }
    session.activity == Activity.Idle -> "Idle"
    else -> "Unknown state"
}

/**
 * What a waiting session asks, in a line: the request itself when the
 * computer says it, such as "Approve Bash: cargo test", else what kind.
 */
fun askText(session: Session): String {
    val summary = session.request?.summary?.takeIf { it.isNotBlank() } ?: return stateText(session)
    return if (AttentionInbox.askOf(session) == Ask.Approval) "Approve $summary" else summary
}

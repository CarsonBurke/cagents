package dev.cagents.mobile.android.ui

import androidx.compose.foundation.background
import androidx.compose.foundation.border
import androidx.compose.foundation.clickable
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.PaddingValues
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.Spacer
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.heightIn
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
import androidx.compose.material3.Icon
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.SnackbarHostState
import androidx.compose.material3.Surface
import androidx.compose.material3.Text
import androidx.compose.runtime.Composable
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.saveable.rememberSaveable
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.semantics.Role
import androidx.compose.ui.semantics.clearAndSetSemantics
import androidx.compose.ui.semantics.contentDescription
import androidx.compose.ui.semantics.heading
import androidx.compose.ui.semantics.selected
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
import dev.cagents.mobile.client.ChannelGroup
import dev.cagents.mobile.client.RowMark
import dev.cagents.mobile.client.RowState
import dev.cagents.mobile.client.SessionEntry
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
    selected: String?,
    onOpen: (String) -> Unit,
    onSettings: () -> Unit,
) {
    val agents by vm.agents.collectAsStateWithLifecycle()
    val collapsed by vm.collapsed.collectAsStateWithLifecycle()
    val settings by vm.settings.collectAsStateWithLifecycle()
    val now = rememberNow()
    // Which channels show their sessions beneath them. A channel holding
    // several sessions has no screen of its own yet, so its row opens
    // beneath it to reach them; it starts closed, like the desktop's.
    var opened by rememberSaveable { mutableStateOf(emptyList<String>()) }
    DestinationScaffold("Projects", vm, snackbar, onSettings) { link, padding ->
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
        val list = rememberLazyListState()
        val rows = Rows(list, selected, now, onOpen, shown.computerChanges, vm::alertSeen)
        LazyColumn(
            state = list,
            contentPadding = PaddingValues(bottom = padding.calculateBottomPadding() + 16.dp),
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
                stickyHeader(key = "project/${project.id}", contentType = "project") {
                    ProjectHeader(project.name.ifBlank { "Untitled project" }, open, project.mark, onToggle = { vm.toggleCollapsed(projectKey) })
                }
                if (!open) return@forEach
                if (project.channels.isEmpty() && project.loose.isEmpty()) {
                    item(key = "empty/${project.id}", contentType = "empty") {
                        Text(
                            "No channels",
                            style = MaterialTheme.typography.bodyMedium,
                            color = MaterialTheme.colorScheme.onSurfaceVariant,
                            modifier = Modifier.fillMaxWidth().heightIn(min = 40.dp).padding(start = titleStart(1), top = 10.dp),
                        )
                    }
                }
                project.channels.forEach { channel ->
                    val channelOpen = channel.id in opened
                    channelRow(rows, channel, channelOpen, onToggle = {
                        opened = if (channelOpen) opened - channel.id else opened + channel.id
                    })
                    if (channelOpen) channel.entries.forEach { sessionRows(rows, "channel/${channel.id}", it, level = 2, groupWorktree = channel.worktree) }
                }
                project.loose.forEach { sessionRows(rows, "project/${project.id}", it, level = 1, groupWorktree = null) }
            }
            if (tree.elsewhere.isNotEmpty()) {
                stickyHeader(key = "elsewhere", contentType = "project") {
                    ProjectHeader("Outside projects", open = null, mark = RowMark.None, onToggle = null)
                }
                tree.elsewhere.forEach { sessionRows(rows, "elsewhere", it, level = 1, groupWorktree = null) }
            }
        }
    }
}

/** What every row of the list shares. */
private class Rows(
    val list: LazyListState,
    val selected: String?,
    val now: Long,
    val onOpen: (String) -> Unit,
    val changes: Int,
    val onSeen: (String, Int) -> Unit,
)

/** Where a row's mark starts at [level]: under the title of the level above. */
private fun indent(level: Int): Dp = 16.dp + 36.dp * (level - 1).coerceAtLeast(0)

/** Where a row's title starts at [level], past its mark. */
private fun titleStart(level: Int): Dp = indent(level) + 36.dp

/**
 * A channel's row. A channel of one session opens it; one of several opens
 * beneath it to list them.
 */
private fun LazyListScope.channelRow(rows: Rows, channel: ChannelGroup, open: Boolean, onToggle: () -> Unit) {
    val key = "channel/${channel.id}"
    item(key = key, contentType = "row") {
        val mark = channel.mark
        val only = channel.entries.singleOrNull()?.takeIf { it.agents.isEmpty() }?.session
        val sessions = channel.entries.sumOf { 1 + it.agents.size }
        MarkAlertSeen(rows.list, key, mark.about?.let(AgentAlerts::seenKey), rows.changes, rows.onSeen)
        SidebarRow(
            title = channel.title.ifBlank { "New channel" },
            kind = "channel",
            lead = { LeadMark(mark.lead, mark.live, fallback = DesktopMark.Channel) },
            worktree = channel.worktree,
            mark = mark,
            level = 1,
            selected = when {
                only != null -> rows.selected == only.id
                // Closed, the row stands for the sessions it hides.
                !open -> channel.entries.any { entry -> rows.selected == entry.session.id || entry.agents.any { it.id == rows.selected } }
                else -> false
            },
            extra = listOfNotNull(
                when (sessions) {
                    0 -> "empty"
                    1 -> null
                    else -> "$sessions sessions"
                },
                only?.let(::openNote),
                lastActive(channel.entries, rows.now),
            ),
            open = open.takeIf { only == null && sessions > 0 },
            onClick = when {
                only != null -> if (only.watchable) ({ rows.onOpen(only.id) }) else null
                sessions > 0 -> onToggle
                else -> null
            },
            onClickLabel = if (only != null) "Open conversation" else if (open) "Hide sessions" else "Show sessions",
            focusFor = only?.id,
        )
    }
}

/**
 * [entry]'s session's row at [level], then those of the agents it started,
 * a level deeper.
 */
private fun LazyListScope.sessionRows(rows: Rows, group: String, entry: SessionEntry, level: Int, groupWorktree: String?) {
    sessionRow(rows, "session/$group/${entry.session.id}", entry.session, level, groupWorktree, nested = false)
    entry.agents.forEach { agent ->
        sessionRow(rows, "agent/$group/${entry.session.id}/${agent.id}", agent, level + 1, groupWorktree, nested = true)
    }
}

private fun LazyListScope.sessionRow(rows: Rows, key: String, session: Session, level: Int, groupWorktree: String?, nested: Boolean) {
    item(key = key, contentType = "row") {
        val state = RowMark.stateOf(session)
        MarkAlertSeen(rows.list, key, AgentAlerts.seenKey(session), rows.changes, rows.onSeen)
        SidebarRow(
            title = sessionTitle(session),
            kind = if (nested) "agent started by the session above" else null,
            lead = { LeadMark(session, live = 1, fallback = if (session.provider.isNullOrBlank()) DesktopMark.Terminal else DesktopMark.Channel) },
            // A session working elsewhere than its channel says where.
            worktree = when (val own = session.worktree) {
                null -> if (groupWorktree != null && session.projectId != null) "main checkout" else null
                groupWorktree -> null
                else -> own
            },
            mark = RowMark(state, about = session, lead = session, live = if (session.exited) 0 else 1),
            level = level,
            selected = rows.selected == session.id,
            extra = listOfNotNull(
                sessionName(session).besideIt(session.providerLabel),
                if (session.exited) "ended" else null,
                openNote(session),
                spokenAge(session.activeAt, rows.now)?.let { "active $it" },
            ),
            dimmed = session.exited,
            open = null,
            onClick = if (session.watchable) ({ rows.onOpen(session.id) }) else null,
            onClickLabel = "Open conversation",
            focusFor = session.id,
        )
    }
}

/** Why a session's row doesn't open it, when it doesn't. */
private fun openNote(session: Session): String? = when {
    session.watchable -> null
    session.surface == SessionSurface.Terminal -> "in a terminal, open it on the computer"
    else -> "open it on the computer"
}

/** When the newest of [entries]' sessions was last active, as TalkBack says it. */
private fun lastActive(entries: List<SessionEntry>, now: Long): String? =
    entries.flatMap { listOf(it.session) + it.agents }
        .mapNotNull { it.activeAt }
        .maxOrNull()
        ?.let { spokenAge(it, now) }
        ?.let { "active $it" }

/**
 * A project's header, kept at the top while its rows scroll beneath it.
 * Tapping it collapses or expands the project, when [open] isn't null;
 * collapsed, it still marks what in it is most pressing, as the desktop's
 * does.
 */
@Composable
private fun ProjectHeader(title: String, open: Boolean?, mark: RowMark, onToggle: (() -> Unit)?) {
    val shown = mark.state?.takeIf { open == false }
    Surface(color = MaterialTheme.colorScheme.surface) {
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
                .padding(start = 16.dp, end = 4.dp, top = 4.dp)
                .clearAndSetSemantics {
                    contentDescription = listOfNotNull(title, shown?.let(::rowStateLabel)).joinToString(", ")
                    heading()
                    if (open != null) stateDescription = if (open) "Expanded" else "Collapsed"
                },
            verticalAlignment = Alignment.CenterVertically,
        ) {
            if (open != null) {
                Icon(DesktopMark.Folder, null, Modifier.size(24.dp), tint = MaterialTheme.colorScheme.onSurfaceVariant)
                Spacer(Modifier.width(12.dp))
            }
            Text(
                title,
                style = MaterialTheme.typography.titleSmall,
                fontWeight = FontWeight.SemiBold,
                maxLines = 1,
                overflow = TextOverflow.Ellipsis,
                modifier = Modifier.weight(1f),
            )
            shown?.let { RowStateMark(it) }
            if (open != null) {
                Icon(
                    if (open) Icons.Outlined.ExpandLess else Icons.Outlined.ExpandMore,
                    null,
                    Modifier.padding(12.dp).size(24.dp),
                    tint = MaterialTheme.colorScheme.onSurfaceVariant,
                )
            }
        }
    }
}

/**
 * A row's leading mark, as the desktop's sidebar draws it: [lead]'s
 * provider's mark, a terminal's glyph for a plain terminal, else
 * [fallback]; with how many sessions are live on it when there are several.
 */
@Composable
private fun LeadMark(lead: Session?, live: Int, fallback: androidx.compose.ui.graphics.vector.ImageVector) {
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
 * state's mark at its end. Beneath the title, only when the state needs the
 * person, what it is about: the request, or the failure. [extra] is said
 * only to TalkBack.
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
    open: Boolean?,
    onClick: (() -> Unit)?,
    onClickLabel: String,
    focusFor: String?,
    dimmed: Boolean = false,
) {
    val status = LocalStatusColors.current
    val about = mark.about.takeIf { mark.needsYou }
    val failed = mark.state == RowState.Failed
    val detail = about?.let { if (failed) it.failure else askText(it) }?.takeIf { it.isNotBlank() }
    Row(
        Modifier
            .fillMaxWidth()
            .then(focusFor?.let { returnFocusTo(it) } ?: Modifier)
            .then(if (onClick != null) Modifier.clickable(onClickLabel = onClickLabel, onClick = onClick) else Modifier)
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
                if (open != null) stateDescription = if (open) "Expanded" else "Collapsed"
            }
            .background(if (selected) MaterialTheme.colorScheme.secondaryContainer else MaterialTheme.colorScheme.surface)
            .heightIn(min = 48.dp)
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
                    fontWeight = if (detail != null) FontWeight.Medium else null,
                    color = if (dimmed) MaterialTheme.colorScheme.onSurfaceVariant else MaterialTheme.colorScheme.onSurface,
                    modifier = Modifier.weight(1f, fill = false),
                )
                worktree?.let { WorktreeChip(it) }
            }
            detail?.let {
                Text(
                    it,
                    style = MaterialTheme.typography.bodyMedium,
                    color = if (failed) MaterialTheme.colorScheme.error else status.attention,
                    maxLines = 1,
                    overflow = TextOverflow.Ellipsis,
                )
            }
        }
        mark.state?.let {
            Spacer(Modifier.width(8.dp))
            RowStateMark(it)
        }
        if (open != null) {
            Spacer(Modifier.width(4.dp))
            Icon(
                if (open) Icons.Outlined.ExpandLess else Icons.Outlined.ExpandMore,
                null,
                Modifier.size(20.dp),
                tint = MaterialTheme.colorScheme.onSurfaceVariant,
            )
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

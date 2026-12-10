package dev.cagents.mobile.android.ui

import androidx.compose.foundation.clickable
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.PaddingValues
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.Spacer
import androidx.compose.foundation.layout.defaultMinSize
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.size
import androidx.compose.foundation.layout.width
import androidx.compose.foundation.lazy.LazyColumn
import androidx.compose.foundation.lazy.LazyListScope
import androidx.compose.foundation.lazy.LazyListState
import androidx.compose.foundation.lazy.rememberLazyListState
import androidx.compose.foundation.shape.RoundedCornerShape
import androidx.compose.material.icons.Icons
import androidx.compose.material.icons.automirrored.outlined.CallSplit
import androidx.compose.material.icons.outlined.ErrorOutline
import androidx.compose.material.icons.outlined.ExpandLess
import androidx.compose.material.icons.outlined.ExpandMore
import androidx.compose.material.icons.outlined.Folder
import androidx.compose.material.icons.outlined.Forum
import androidx.compose.material.icons.outlined.SmartToy
import androidx.compose.material.icons.outlined.Terminal
import androidx.compose.material3.Icon
import androidx.compose.material3.ListItem
import androidx.compose.material3.ListItemDefaults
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
import androidx.compose.ui.semantics.semantics
import androidx.compose.ui.semantics.stateDescription
import androidx.compose.ui.text.font.FontWeight
import androidx.compose.ui.text.style.TextOverflow
import androidx.compose.ui.unit.dp
import androidx.lifecycle.compose.collectAsStateWithLifecycle
import dev.cagents.mobile.android.data.CollapsedGroups
import dev.cagents.mobile.client.AgentAlerts
import dev.cagents.mobile.client.ChannelGroup
import dev.cagents.mobile.client.ProjectGroup
import dev.cagents.mobile.client.SessionEntry
import dev.cagents.mobile.client.Tally
import dev.cagents.mobile.client.computerName
import dev.cagents.mobile.protocol.Activity
import dev.cagents.mobile.protocol.Session
import dev.cagents.mobile.protocol.Surface as SessionSurface
import dev.cagents.mobile.protocol.WaitingFor

/**
 * Every agent on the computer, as its desktop sidebar arranges them:
 * projects, their channels, then each channel's sessions.
 */
@Composable
fun AgentsScreen(
    vm: MainViewModel,
    snackbar: SnackbarHostState,
    selected: String?,
    onOpen: (String) -> Unit,
    onSettings: () -> Unit,
) {
    val agents by vm.agents.collectAsStateWithLifecycle()
    val collapsed by vm.collapsed.collectAsStateWithLifecycle()
    val now = rememberNow()
    val settings by vm.settings.collectAsStateWithLifecycle()
    // Projects whose empty channels are listed; folded by default.
    var emptyShown by rememberSaveable { mutableStateOf(emptySet<String>()) }
    DestinationScaffold("Agents", vm, snackbar, onSettings) { link, padding ->
        val shown = agents
        when {
            shown == null -> Unit
            shown.tree.isEmpty -> EmptyState(
                Icons.Outlined.SmartToy,
                "No agents yet",
                "Agents you start in cagents on the computer appear here, under their projects and channels.",
                Modifier.padding(padding),
            )
            else -> {
                val tree = shown.tree
                val list = rememberLazyListState()
                LazyColumn(
                    state = list,
                    contentPadding = PaddingValues(top = padding.calculateTopPadding(), bottom = padding.calculateBottomPadding() + 16.dp),
                    modifier = Modifier.fillMaxSize(),
                ) {
                    if (!link.sidebar) {
                        item(key = "update", contentType = "notice") {
                            Notice(
                                "Channels and worktrees show here once cagents on " +
                                    "${computerName(settings.name, link.host, settings.host).ifBlank { "the computer" }} is updated. " +
                                    "Until then agents are listed by project.",
                            )
                        }
                    }
                    tree.projects.forEach { project ->
                        val projectKey = CollapsedGroups.projectKey(project.id)
                        val open = projectKey !in collapsed
                        projectHeader(project, open, onToggle = { vm.toggleCollapsed(projectKey) })
                        if (open) {
                            // Channels with agents keep the desktop's order; empty
                            // ones fold into one row after them, so that the agents
                            // aren't pushed below the fold.
                            val (busy, empty) = project.channels.partition { it.entries.isNotEmpty() }
                            busy.forEach { channel ->
                                val channelKey = CollapsedGroups.channelKey(channel.id)
                                val channelOpen = channelKey !in collapsed
                                channelHeader(project, channel, channelOpen, onToggle = { vm.toggleCollapsed(channelKey) })
                                if (channelOpen) sessionRows("${project.id}/${channel.id}", channel.entries, channel.worktree, selected, now, onOpen, list, shown.computerChanges, vm::alertSeen)
                            }
                            if (empty.isNotEmpty()) {
                                val showEmpty = project.id in emptyShown
                                item(key = "empty/${project.id}", contentType = "channel") {
                                    GroupHeader(
                                        icon = Icons.Outlined.Forum,
                                        title = if (empty.size == 1) "1 channel without agents" else "${empty.size} channels without agents",
                                        open = showEmpty,
                                        summary = null,
                                        tally = null,
                                        onToggle = { emptyShown = if (showEmpty) emptyShown - project.id else emptyShown + project.id },
                                        level = 1,
                                        quiet = true,
                                    )
                                }
                                if (showEmpty) empty.forEach { channel -> channelHeader(project, channel, open = false, onToggle = {}) }
                            }
                            if (project.loose.isNotEmpty()) {
                                subheader("loose/${project.id}", if (project.channels.isEmpty()) null else "Not in a channel")
                                sessionRows("${project.id}/loose", project.loose, null, selected, now, onOpen, list, shown.computerChanges, vm::alertSeen)
                            }
                        }
                    }
                    if (tree.elsewhere.isNotEmpty()) {
                        item(key = "elsewhere", contentType = "project") {
                            GroupHeader(
                                icon = Icons.Outlined.Folder,
                                title = "Outside projects",
                                open = null,
                                summary = null,
                                tally = null,
                                onToggle = null,
                                level = 0,
                            )
                        }
                        sessionRows("elsewhere", tree.elsewhere, null, selected, now, onOpen, list, shown.computerChanges, vm::alertSeen)
                    }
                }
            }
        }
    }
}

private fun LazyListScope.projectHeader(project: ProjectGroup, open: Boolean, onToggle: () -> Unit) {
    item(key = "project/${project.id}", contentType = "project") {
        GroupHeader(
            icon = Icons.Outlined.Folder,
            title = project.name.ifBlank { "Untitled project" },
            open = open,
            summary = if (open) null else tallyText(project.tally, channels = project.channels.size),
            tally = project.tally,
            onToggle = onToggle,
            level = 0,
        )
    }
}

private fun LazyListScope.channelHeader(project: ProjectGroup, channel: ChannelGroup, open: Boolean, onToggle: () -> Unit) {
    item(key = "channel/${project.id}/${channel.id}", contentType = "channel") {
        val empty = channel.entries.isEmpty()
        GroupHeader(
            icon = Icons.Outlined.Forum,
            title = channel.title.ifBlank { "New channel" },
            worktree = channel.worktree,
            // An empty channel has nothing to show or hide.
            open = if (empty) null else open,
            // An empty channel is one quiet line, so the agents stand out.
            summary = if (empty || open) null else tallyText(channel.tally, channels = null),
            quiet = empty,
            tally = channel.tally,
            onToggle = if (empty) null else onToggle,
            level = 1,
        )
    }
}

private fun LazyListScope.subheader(key: String, title: String?) {
    if (title == null) return
    item(key = key, contentType = "subheader") {
        Text(
            title,
            style = MaterialTheme.typography.labelLarge,
            color = MaterialTheme.colorScheme.onSurfaceVariant,
            modifier = Modifier
                .fillMaxWidth()
                .padding(start = 56.dp, end = 16.dp, top = 12.dp, bottom = 4.dp)
                .semantics { heading() },
        )
    }
}

/** "3 agents · 1 needs you · 2 working", for a collapsed group. */
private fun tallyText(tally: Tally, channels: Int?): String = buildList {
    if (channels != null && channels > 0) add(if (channels == 1) "1 channel" else "$channels channels")
    add(if (tally.sessions == 1) "1 agent" else "${tally.sessions} agents")
    if (tally.waiting > 0) add(if (tally.waiting == 1) "1 needs you" else "${tally.waiting} need you")
    if (tally.working > 0) add("${tally.working} working")
}.joinToString(" · ")

/**
 * A project's or channel's row. Tapping it collapses or expands what is
 * under it, when [open] isn't null; a collapsed group says what it holds.
 */
@Composable
private fun GroupHeader(
    icon: androidx.compose.ui.graphics.vector.ImageVector,
    title: String,
    open: Boolean?,
    summary: String?,
    tally: Tally?,
    onToggle: (() -> Unit)?,
    level: Int,
    worktree: String? = null,
    quiet: Boolean = false,
) {
    val status = LocalStatusColors.current
    val project = level == 0
    Row(
        Modifier
            .fillMaxWidth()
            .then(if (onToggle != null) Modifier.clickable(onClickLabel = if (open == true) "Collapse" else "Expand", role = Role.Button, onClick = onToggle) else Modifier)
            .defaultMinSize(minHeight = 48.dp)
            .padding(start = if (project) 16.dp else 32.dp, end = 8.dp, top = if (project) 12.dp else if (quiet) 0.dp else 4.dp, bottom = if (quiet) 0.dp else 4.dp)
            // One description for the row: a merged child's own description
            // would be read in place of the title.
            .clearAndSetSemantics {
                contentDescription = listOfNotNull(title, worktree?.let { "worktree $it" }, summary).joinToString(", ")
                if (project) heading()
                if (quiet) stateDescription = "No agents"
                if (open != null) stateDescription = if (open) "Expanded" else "Collapsed"
            },
        verticalAlignment = Alignment.CenterVertically,
    ) {
        Icon(icon, null, Modifier.size(20.dp), tint = MaterialTheme.colorScheme.onSurfaceVariant)
        Spacer(Modifier.width(16.dp))
        androidx.compose.foundation.layout.Column(Modifier.weight(1f)) {
            Row(verticalAlignment = Alignment.CenterVertically, horizontalArrangement = Arrangement.spacedBy(8.dp)) {
                Text(
                    title,
                    style = when {
                        project -> MaterialTheme.typography.titleSmall
                        quiet -> MaterialTheme.typography.bodyMedium
                        else -> MaterialTheme.typography.bodyLarge
                    },
                    fontWeight = when {
                        project -> FontWeight.SemiBold
                        quiet -> null
                        else -> FontWeight.Medium
                    },
                    color = when {
                        project -> MaterialTheme.colorScheme.primary
                        quiet -> MaterialTheme.colorScheme.onSurfaceVariant
                        else -> MaterialTheme.colorScheme.onSurface
                    },
                    maxLines = 1,
                    overflow = TextOverflow.Ellipsis,
                    modifier = Modifier.weight(1f, fill = false),
                )
                worktree?.let { WorktreeChip(it) }
            }
            summary?.let {
                Text(
                    it,
                    style = MaterialTheme.typography.bodySmall,
                    color = MaterialTheme.colorScheme.onSurfaceVariant,
                    maxLines = 1,
                    overflow = TextOverflow.Ellipsis,
                )
            }
        }
        // A collapsed group still shows how many of its agents wait on the person.
        if (tally != null && tally.waiting > 0 && open != true) {
            Surface(color = status.attention, contentColor = status.onAttention, shape = RoundedCornerShape(50)) {
                Text(
                    "${tally.waiting}",
                    style = MaterialTheme.typography.labelMedium,
                    modifier = Modifier
                        .padding(horizontal = 8.dp, vertical = 2.dp)
                        // The summary already says it in words.
                        .clearAndSetSemantics {},
                )
            }
            Spacer(Modifier.width(8.dp))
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

private fun LazyListScope.sessionRows(
    group: String,
    entries: List<SessionEntry>,
    groupWorktree: String?,
    selected: String?,
    now: Long,
    onOpen: (String) -> Unit,
    list: LazyListState,
    changes: Int,
    onSeen: (String, Int) -> Unit,
) {
    entries.forEach { entry ->
        val session = entry.session
        val sessionKey = "session/$group/${session.id}"
        item(key = sessionKey, contentType = "session") {
            MarkAlertSeen(list, sessionKey, AgentAlerts.seenKey(session), changes, onSeen)
            SessionRow(session, groupWorktree, selected == session.id, now, onOpen)
        }
        entry.agents.forEach { agent ->
            val agentKey = "agent/$group/${session.id}/${agent.id}"
            item(key = agentKey, contentType = "agent") {
                MarkAlertSeen(list, agentKey, AgentAlerts.seenKey(agent), changes, onSeen)
                SessionRow(agent, groupWorktree, selected == agent.id, now, onOpen, nested = true)
            }
        }
    }
}

/** What a session is doing, in words: the state isn't carried by colour or icon alone. */
fun stateText(session: Session): String = when {
    session.exited -> "Exited"
    session.activity == Activity.Working -> "Working"
    session.activity == Activity.Waiting -> when (session.waitingFor) {
        WaitingFor.Approval -> "Needs your approval"
        WaitingFor.Question -> "Asks you a question"
        WaitingFor.Plan -> "Plan to review"
        else -> "Waiting for you"
    }
    session.activity == Activity.Idle -> "Idle"
    else -> "Unknown state"
}

@Composable
internal fun SessionRow(
    session: Session,
    groupWorktree: String?,
    selected: Boolean,
    now: Long,
    onOpen: (String) -> Unit,
    nested: Boolean = false,
) {
    val status = LocalStatusColors.current
    val terminal = session.surface == SessionSurface.Terminal
    val openable = session.watchable
    val waiting = session.activity == Activity.Waiting && !session.exited
    val age = relativeAge(session.activeAt, now)
    val name = sessionName(session)
    val details = listOfNotNull(
        stateText(session),
        if (nested) "Agent" else null,
        name.besideIt(session.providerLabel),
        if (terminal) "Terminal" else null,
        age,
    )
    val spoken = listOfNotNull(
        stateText(session),
        if (nested) "agent started by the session above" else null,
        name.besideIt(session.providerLabel),
        if (terminal) "in a terminal, open it on the computer" else null,
        spokenAge(session.activeAt, now)?.let { "active $it" },
        session.failure?.takeIf { it.isNotBlank() }?.let { "problem: $it" },
    ).joinToString(", ")
    // A session working elsewhere than its channel says where.
    val worktree = when (val own = session.worktree) {
        null -> if (groupWorktree != null && session.projectId != null) "main checkout" else null
        groupWorktree -> null
        else -> own
    }

    ListItem(
        modifier = Modifier
            .then(returnFocusTo(session.id))
            .then(if (openable) Modifier.clickable(onClickLabel = "Open conversation") { onOpen(session.id) } else Modifier)
            // One description for the row, title first: a merged child's own
            // description would be read in place of the title.
            .clearAndSetSemantics {
                contentDescription = listOfNotNull(name.text, worktree?.let { "worktree $it" }, spoken).joinToString(", ")
                this.selected = selected
            }
            .padding(start = if (nested) 56.dp else 32.dp),
        colors = ListItemDefaults.colors(
            containerColor = if (selected) MaterialTheme.colorScheme.secondaryContainer else MaterialTheme.colorScheme.surface,
            headlineColor = if (openable || waiting) MaterialTheme.colorScheme.onSurface else MaterialTheme.colorScheme.onSurfaceVariant,
        ),
        leadingContent = {
            if (terminal && !waiting && session.activity != Activity.Working) {
                Icon(Icons.Outlined.Terminal, null, Modifier.size(20.dp), tint = MaterialTheme.colorScheme.onSurfaceVariant)
            } else {
                ActivityMark(session.activity, session.exited)
            }
        },
        headlineContent = {
            Row(verticalAlignment = Alignment.CenterVertically, horizontalArrangement = Arrangement.spacedBy(8.dp)) {
                Text(
                    name.text,
                    maxLines = 1,
                    overflow = TextOverflow.Ellipsis,
                    style = if (nested) MaterialTheme.typography.bodyMedium else MaterialTheme.typography.bodyLarge,
                    modifier = Modifier.weight(1f, fill = false),
                )
                worktree?.let { WorktreeChip(it) }
            }
        },
        supportingContent = {
            androidx.compose.foundation.layout.Column {
                Text(
                    details.joinToString(" · "),
                    maxLines = 1,
                    overflow = TextOverflow.Ellipsis,
                    color = if (waiting) status.attention else MaterialTheme.colorScheme.onSurfaceVariant,
                    fontWeight = if (waiting) FontWeight.Medium else null,
                )
                // A reported problem, such as a usage limit, said plainly: what
                // failed is detailed in Attention, not shouted on every row.
                session.failure?.takeIf { it.isNotBlank() }?.let {
                    Row(verticalAlignment = Alignment.CenterVertically) {
                        Icon(Icons.Outlined.ErrorOutline, null, Modifier.size(14.dp), tint = MaterialTheme.colorScheme.onSurfaceVariant)
                        Spacer(Modifier.width(4.dp))
                        Text(
                            it,
                            style = MaterialTheme.typography.bodySmall,
                            color = MaterialTheme.colorScheme.onSurfaceVariant,
                            maxLines = 1,
                            overflow = TextOverflow.Ellipsis,
                        )
                    }
                }
            }
        },
    )
}

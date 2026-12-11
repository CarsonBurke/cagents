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
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.size
import androidx.compose.foundation.layout.width
import androidx.compose.foundation.lazy.LazyColumn
import androidx.compose.foundation.lazy.LazyListScope
import androidx.compose.foundation.lazy.LazyListState
import androidx.compose.foundation.lazy.rememberLazyListState
import androidx.compose.foundation.shape.CircleShape
import androidx.compose.foundation.shape.RoundedCornerShape
import androidx.compose.material.icons.Icons
import androidx.compose.material.icons.automirrored.outlined.CallSplit
import androidx.compose.material.icons.outlined.ErrorOutline
import androidx.compose.material.icons.outlined.ExpandLess
import androidx.compose.material.icons.outlined.ExpandMore
import androidx.compose.material.icons.outlined.Forum
import androidx.compose.material.icons.outlined.SmartToy
import androidx.compose.material.icons.outlined.Terminal
import androidx.compose.material3.CircularProgressIndicator
import androidx.compose.material3.Icon
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.SnackbarHostState
import androidx.compose.material3.Surface
import androidx.compose.material3.Text
import androidx.compose.runtime.Composable
import androidx.compose.runtime.SideEffect
import androidx.compose.runtime.getValue
import androidx.compose.runtime.remember
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.graphics.Color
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
import androidx.lifecycle.compose.collectAsStateWithLifecycle
import dev.cagents.mobile.android.data.CollapsedGroups
import dev.cagents.mobile.client.AgentAlerts
import dev.cagents.mobile.client.AgentsTree
import dev.cagents.mobile.client.Ask
import dev.cagents.mobile.client.AttentionInbox
import dev.cagents.mobile.client.ChannelGroup
import dev.cagents.mobile.client.ProjectGroup
import dev.cagents.mobile.client.ProjectItem
import dev.cagents.mobile.client.SessionEntry
import dev.cagents.mobile.client.Tally
import dev.cagents.mobile.client.computerName
import dev.cagents.mobile.protocol.Activity
import dev.cagents.mobile.protocol.Session
import dev.cagents.mobile.protocol.Surface as SessionSurface

/**
 * Every agent on the computer, for following them: its projects and their
 * channels as the desktop sidebar has them, those with an agent waiting on
 * the person first, then those at work. A row says only what its mark and
 * place don't: what a waiting agent asks, a problem, where it works.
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
    DestinationScaffold("Agents", vm, snackbar, onSettings) { link, padding ->
        val shown = agents
        val tree = remember(shown?.tree) { shown?.tree?.following() }
        // Which provider runs an agent tells rows apart only when they differ.
        val providers = remember(shown?.tree) { shown?.tree?.providers ?: 0 }
        when {
            shown == null || tree == null -> Unit
            tree.isEmpty -> EmptyState(
                Icons.Outlined.SmartToy,
                "No agents yet",
                "Agents you start in cagents on the computer appear here, under their projects and channels.",
                Modifier.padding(padding),
            )
            else -> {
                val list = rememberLazyListState()
                // A lazy list keeps the row it shows first in place when a group
                // moves above it, so a project that starts needing the person
                // would land out of view. At the top, the list stays at the top;
                // asked in the same frame, before layout.
                val seenTree = remember { arrayOf<AgentsTree?>(tree) }
                SideEffect {
                    if (tree !== seenTree[0]) {
                        seenTree[0] = tree
                        if (list.firstVisibleItemIndex == 0 && list.firstVisibleItemScrollOffset == 0) list.requestScrollToItem(0)
                    }
                }
                val rows = Rows(list, selected, now, onOpen, shown.computerChanges, vm::alertSeen, showProvider = providers > 1)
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
                        if (!open) return@forEach
                        project.byUrgency.forEach { item ->
                            when (item) {
                                is ProjectItem.Loose -> session(rows, "${project.id}/loose", item.entry, level = 1, groupWorktree = null)
                                is ProjectItem.Channel -> {
                                    val channel = item.channel
                                    val only = channel.only
                                    if (only != null) {
                                        // A channel of one agent is that agent's row, titled by the channel.
                                        session(rows, "${project.id}/${channel.id}", only, level = 1, groupWorktree = channel.worktree, channel = channel.title.ifBlank { null })
                                    } else {
                                        val channelKey = CollapsedGroups.channelKey(channel.id)
                                        val channelOpen = channelKey !in collapsed
                                        channelHeader(project, channel, channelOpen, onToggle = { vm.toggleCollapsed(channelKey) })
                                        if (channelOpen) {
                                            channel.entries.forEach { session(rows, "${project.id}/${channel.id}", it, level = 2, groupWorktree = channel.worktree) }
                                        }
                                    }
                                }
                            }
                        }
                    }
                    if (tree.elsewhere.isNotEmpty()) {
                        item(key = "elsewhere", contentType = "project") {
                            GroupHeader(title = "Outside projects", open = null, tally = null, onToggle = null, level = 0, modifier = Modifier.animateItem())
                        }
                        tree.elsewhere.forEach { session(rows, "elsewhere", it, level = 1, groupWorktree = null) }
                    }
                }
            }
        }
    }
}

/** What every session row of one list shares. */
private class Rows(
    val list: LazyListState,
    val selected: String?,
    val now: Long,
    val onOpen: (String) -> Unit,
    val changes: Int,
    val onSeen: (String, Int) -> Unit,
    val showProvider: Boolean,
)

private fun Rows.item(scope: LazyListScope, key: String, session: Session, level: Int, groupWorktree: String?, channel: String?, nested: Boolean) {
    scope.item(key = key, contentType = "session") {
        MarkAlertSeen(list, key, AgentAlerts.seenKey(session), changes, onSeen)
        SessionRow(
            session,
            groupWorktree,
            selected == session.id,
            now,
            onOpen,
            level = level,
            channel = channel,
            nested = nested,
            showProvider = showProvider,
            // Groups move as their agents' states change: they slide rather than jump under a finger.
            modifier = Modifier.animateItem(),
        )
    }
}

/**
 * [entry]'s row at [level], then the agents its session started, a level
 * deeper. [channel] titles a row that stands for its channel.
 */
private fun LazyListScope.session(rows: Rows, group: String, entry: SessionEntry, level: Int, groupWorktree: String?, channel: String? = null) {
    val session = entry.session
    rows.item(this, "session/$group/${session.id}", session, level, groupWorktree, channel, nested = false)
    entry.agents.forEach { agent ->
        rows.item(this, "agent/$group/${session.id}/${agent.id}", agent, level + 1, groupWorktree, channel = null, nested = true)
    }
}

private fun LazyListScope.projectHeader(project: ProjectGroup, open: Boolean, onToggle: () -> Unit) {
    item(key = "project/${project.id}", contentType = "project") {
        GroupHeader(
            title = project.name.ifBlank { "Untitled project" },
            open = open,
            tally = project.tally,
            onToggle = onToggle,
            level = 0,
            modifier = Modifier.animateItem(),
        )
    }
}

private fun LazyListScope.channelHeader(project: ProjectGroup, channel: ChannelGroup, open: Boolean, onToggle: () -> Unit) {
    item(key = "channel/${project.id}/${channel.id}", contentType = "channel") {
        GroupHeader(
            title = channel.title.ifBlank { "New channel" },
            worktree = channel.worktree,
            open = open,
            tally = channel.tally,
            onToggle = onToggle,
            level = 1,
            modifier = Modifier.animateItem(),
        )
    }
}

/** "3 agents, 1 needs you, 2 working", as TalkBack says what a collapsed group holds. */
private fun tallyText(tally: Tally): String = buildList {
    add(if (tally.sessions == 1) "1 agent" else "${tally.sessions} agents")
    if (tally.waiting > 0) add(if (tally.waiting == 1) "1 needs you" else "${tally.waiting} need you")
    if (tally.working > 0) add("${tally.working} working")
}.joinToString(", ")

/** Where a row's mark starts at [level]: under the title of the level above. */
private fun indent(level: Int): Dp = 16.dp + 36.dp * (level - 1).coerceAtLeast(0)

/**
 * A project's or channel's row. Tapping it collapses or expands what is
 * under it, when [open] isn't null; collapsed, it shows how many of its
 * agents wait on the person and how many work.
 */
@Composable
private fun GroupHeader(
    title: String,
    open: Boolean?,
    tally: Tally?,
    onToggle: (() -> Unit)?,
    level: Int,
    worktree: String? = null,
    modifier: Modifier = Modifier,
) {
    val project = level == 0
    val summary = tally?.takeIf { open == false }?.let(::tallyText)
    Row(
        modifier
            .fillMaxWidth()
            .then(if (onToggle != null) Modifier.clickable(onClickLabel = if (open == true) "Collapse" else "Expand", role = Role.Button, onClick = onToggle) else Modifier)
            .heightIn(min = 48.dp)
            .padding(start = indent(level), end = 4.dp, top = if (project) 8.dp else 0.dp)
            // One description for the row: a merged child's own description
            // would be read in place of the title.
            .clearAndSetSemantics {
                contentDescription = listOfNotNull(title, if (project) null else "channel", worktree?.let { "worktree $it" }, summary).joinToString(", ")
                if (project) heading()
                if (open != null) stateDescription = if (open) "Expanded" else "Collapsed"
            },
        verticalAlignment = Alignment.CenterVertically,
    ) {
        if (!project) {
            // A project's title stands out by its colour; a channel's by this mark.
            Box(Modifier.size(24.dp), contentAlignment = Alignment.Center) {
                Icon(Icons.Outlined.Forum, null, Modifier.size(18.dp), tint = MaterialTheme.colorScheme.onSurfaceVariant)
            }
            Spacer(Modifier.width(12.dp))
        }
        Row(Modifier.weight(1f), verticalAlignment = Alignment.CenterVertically, horizontalArrangement = Arrangement.spacedBy(8.dp)) {
            Text(
                title,
                style = if (project) MaterialTheme.typography.titleSmall else MaterialTheme.typography.bodyLarge,
                fontWeight = if (project) FontWeight.SemiBold else FontWeight.Medium,
                color = if (project) MaterialTheme.colorScheme.primary else MaterialTheme.colorScheme.onSurface,
                maxLines = 1,
                overflow = TextOverflow.Ellipsis,
                modifier = Modifier.weight(1f, fill = false),
            )
            worktree?.let { WorktreeChip(it) }
        }
        if (tally != null && open == false) TallyMarks(tally)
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

/**
 * How many of a collapsed group's agents wait on the person, and how many
 * work, by their marks; with neither, how many it holds.
 */
@Composable
private fun TallyMarks(tally: Tally) {
    val status = LocalStatusColors.current
    Row(verticalAlignment = Alignment.CenterVertically, horizontalArrangement = Arrangement.spacedBy(8.dp)) {
        if (tally.waiting == 0 && tally.working == 0) {
            Text("${tally.sessions}", style = MaterialTheme.typography.labelMedium, color = MaterialTheme.colorScheme.onSurfaceVariant)
        }
        if (tally.waiting > 0) {
            Surface(color = status.attention, contentColor = status.onAttention, shape = RoundedCornerShape(50)) {
                Text("${tally.waiting}", style = MaterialTheme.typography.labelMedium, modifier = Modifier.padding(horizontal = 8.dp, vertical = 2.dp))
            }
        }
        if (tally.working > 0) {
            Row(verticalAlignment = Alignment.CenterVertically) {
                CircularProgressIndicator(
                    progress = { 0.75f },
                    modifier = Modifier.size(12.dp),
                    strokeWidth = 2.dp,
                    color = status.working,
                    trackColor = Color.Transparent,
                )
                Spacer(Modifier.width(4.dp))
                Text("${tally.working}", style = MaterialTheme.typography.labelMedium, color = MaterialTheme.colorScheme.onSurfaceVariant)
            }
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

private val Session.waiting: Boolean get() = activity == Activity.Waiting && !exited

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

/**
 * A session's row: its state's mark, its name, and beneath it only what the
 * mark doesn't say: what it asks while waiting, else a problem it reports.
 * With [channel], the title of the channel it is alone in, the row stands
 * for that channel, titled by it, with the session's name beneath. The rest
 * (its state in words, provider, a terminal's) is in its description.
 */
@Composable
internal fun SessionRow(
    session: Session,
    groupWorktree: String?,
    selected: Boolean,
    now: Long,
    onOpen: (String) -> Unit,
    level: Int = 1,
    channel: String? = null,
    nested: Boolean = false,
    showProvider: Boolean = false,
    modifier: Modifier = Modifier,
) {
    val status = LocalStatusColors.current
    val terminal = session.surface == SessionSurface.Terminal
    val openable = session.watchable
    val waiting = session.waiting
    val name = sessionName(session)
    val failure = session.failure?.takeIf { it.isNotBlank() && !waiting && session.activity != Activity.Working }
    val provider = name.besideIt(session.providerLabel)
    val detail = listOfNotNull(
        when {
            waiting -> askText(session)
            failure != null -> failure
            channel != null -> name.text
            else -> null
        },
        provider?.takeIf { showProvider },
    ).joinToString(" · ").ifBlank { null }
    val spoken = listOfNotNull(
        channel?.let { "$it, channel" },
        name.text,
        if (nested) "agent started by the session above" else null,
        stateText(session),
        session.request?.summary?.takeIf { waiting && it.isNotBlank() },
        provider,
        if (terminal) "in a terminal, open it on the computer" else null,
        spokenAge(session.activeAt, now)?.let { "active $it" },
        // Read even while the row shows what it asks instead.
        session.failure?.takeIf { it.isNotBlank() }?.let { "problem: $it" },
    )
    // A session working elsewhere than its channel says where.
    val worktree = when (val own = session.worktree) {
        null -> if (groupWorktree != null && session.projectId != null) "main checkout" else null
        // A row that stands for its channel has no header to show the channel's.
        groupWorktree -> own.takeIf { channel != null }
        else -> own
    }

    Row(
        modifier
            .fillMaxWidth()
            .then(returnFocusTo(session.id))
            .then(if (openable) Modifier.clickable(onClickLabel = "Open conversation") { onOpen(session.id) } else Modifier)
            // One description for the row, title first: a merged child's own
            // description would be read in place of the title.
            .clearAndSetSemantics {
                contentDescription = (listOf(spoken.first()) + listOfNotNull(worktree?.let { "worktree $it" }) + spoken.drop(1)).joinToString(", ")
                this.selected = selected
            }
            .background(if (selected) MaterialTheme.colorScheme.secondaryContainer else MaterialTheme.colorScheme.surface)
            .heightIn(min = 48.dp)
            .padding(start = indent(level), end = 16.dp, top = 6.dp, bottom = 6.dp),
        verticalAlignment = Alignment.CenterVertically,
    ) {
        StateMark(session)
        Spacer(Modifier.width(12.dp))
        Column(Modifier.weight(1f)) {
            Row(verticalAlignment = Alignment.CenterVertically, horizontalArrangement = Arrangement.spacedBy(8.dp)) {
                // Titled by its channel, it says so, unlike a session in none.
                if (channel != null) {
                    Icon(Icons.Outlined.Forum, null, Modifier.size(16.dp), tint = MaterialTheme.colorScheme.onSurfaceVariant)
                }
                Text(
                    channel ?: name.text,
                    maxLines = 1,
                    overflow = TextOverflow.Ellipsis,
                    style = MaterialTheme.typography.bodyLarge,
                    color = when {
                        session.exited -> MaterialTheme.colorScheme.onSurfaceVariant
                        openable || waiting -> MaterialTheme.colorScheme.onSurface
                        else -> MaterialTheme.colorScheme.onSurfaceVariant
                    },
                    modifier = Modifier.weight(1f, fill = false),
                )
                worktree?.let { WorktreeChip(it) }
            }
            detail?.let {
                Row(verticalAlignment = Alignment.CenterVertically) {
                    if (failure != null) {
                        Icon(Icons.Outlined.ErrorOutline, null, Modifier.size(14.dp), tint = MaterialTheme.colorScheme.onSurfaceVariant)
                        Spacer(Modifier.width(4.dp))
                    }
                    Text(
                        it,
                        style = MaterialTheme.typography.bodyMedium,
                        color = if (waiting) status.attention else MaterialTheme.colorScheme.onSurfaceVariant,
                        fontWeight = if (waiting) FontWeight.Medium else null,
                        maxLines = 1,
                        overflow = TextOverflow.Ellipsis,
                    )
                }
            }
        }
        Spacer(Modifier.width(8.dp))
        if (terminal) {
            Icon(Icons.Outlined.Terminal, null, Modifier.size(16.dp), tint = MaterialTheme.colorScheme.onSurfaceVariant)
            Spacer(Modifier.width(6.dp))
        }
        relativeAge(session.activeAt, now)?.let {
            Text(it, style = MaterialTheme.typography.labelMedium, color = MaterialTheme.colorScheme.onSurfaceVariant)
        }
    }
}

/**
 * A session's state by shape as well as colour: what a waiting session asks
 * by its kind's mark, a ring while it works, a dot when idle, an empty ring
 * once it has exited.
 */
@Composable
private fun StateMark(session: Session) {
    val status = LocalStatusColors.current
    Box(Modifier.size(24.dp), contentAlignment = Alignment.Center) {
        when {
            session.waiting -> Icon(askIcon(AttentionInbox.askOf(session)), null, Modifier.size(18.dp), tint = status.attention)
            session.exited -> Box(Modifier.size(10.dp).border(1.5.dp, MaterialTheme.colorScheme.outline, CircleShape))
            else -> ActivityMark(session.activity, exited = false)
        }
    }
}

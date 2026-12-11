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
import androidx.compose.foundation.shape.CircleShape
import androidx.compose.material.icons.Icons
import androidx.compose.material.icons.automirrored.outlined.CallSplit
import androidx.compose.material.icons.outlined.ErrorOutline
import androidx.compose.material.icons.outlined.Terminal
import androidx.compose.material3.Icon
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.SnackbarHostState
import androidx.compose.material3.Text
import androidx.compose.runtime.Composable
import androidx.compose.runtime.getValue
import androidx.compose.runtime.remember
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.semantics.clearAndSetSemantics
import androidx.compose.ui.semantics.contentDescription
import androidx.compose.ui.semantics.heading
import androidx.compose.ui.semantics.selected
import androidx.compose.ui.semantics.semantics
import androidx.compose.ui.text.font.FontWeight
import androidx.compose.ui.text.style.TextOverflow
import androidx.compose.ui.unit.dp
import androidx.lifecycle.compose.collectAsStateWithLifecycle
import dev.cagents.mobile.client.AgentsTree
import dev.cagents.mobile.client.AttentionInbox
import dev.cagents.mobile.protocol.Activity
import dev.cagents.mobile.protocol.Session
import dev.cagents.mobile.protocol.Surface as SessionSurface

/**
 * Work in progress. The phone can't yet show changes, pull requests or the
 * Work board (#6739); until it can, this lists what it does know of: the
 * linked worktrees agents work in, by branch, with those agents.
 */
@Composable
fun WorkScreen(
    vm: MainViewModel,
    snackbar: SnackbarHostState,
    selected: String?,
    onOpen: (String) -> Unit,
    onSettings: () -> Unit,
) {
    val agents by vm.agents.collectAsStateWithLifecycle()
    val tree = agents?.tree
    val now = rememberNow()
    DestinationScaffold("Work", vm, snackbar, onSettings) { _, padding ->
        val branches = remember(tree) { tree?.let(::branches).orEmpty() }
        val providers = remember(tree) { tree?.providers ?: 0 }
        val channels = remember(tree) {
            tree?.projects.orEmpty().flatMap { project -> project.channels.map { it.id to it.title.ifBlank { "New channel" } } }.toMap()
        }
        LazyColumn(
            contentPadding = PaddingValues(top = padding.calculateTopPadding(), bottom = padding.calculateBottomPadding() + 16.dp),
            modifier = Modifier.fillMaxSize(),
        ) {
            item(key = "notice", contentType = "notice") {
                Notice(
                    "Changes, commits and pull requests aren't on the phone yet. Review them in the Work view on the computer. " +
                        "Here are the branches your agents work in.",
                )
            }
            if (branches.isEmpty()) {
                item(key = "empty", contentType = "empty") {
                    Text(
                        "No agent is working in a branch of its own.",
                        style = MaterialTheme.typography.bodyMedium,
                        color = MaterialTheme.colorScheme.onSurfaceVariant,
                        modifier = Modifier.clearOfSides().padding(horizontal = 16.dp, vertical = 24.dp),
                    )
                }
            }
            branches.forEach { branch ->
                item(key = "branch/${branch.projectId}/${branch.name}", contentType = "branch") {
                    Row(
                        Modifier
                            .fillMaxWidth()
                            .clearOfSides()
                            .padding(start = 16.dp, end = 16.dp, top = 16.dp, bottom = 4.dp)
                            .semantics(mergeDescendants = true) { heading() },
                        verticalAlignment = Alignment.CenterVertically,
                    ) {
                        Icon(Icons.AutoMirrored.Outlined.CallSplit, null, Modifier.size(20.dp), tint = MaterialTheme.colorScheme.primary)
                        Spacer(Modifier.width(16.dp))
                        Column {
                            Text(branch.name, style = MaterialTheme.typography.titleSmall, maxLines = 1, overflow = TextOverflow.Ellipsis)
                            Text(branch.project, style = MaterialTheme.typography.bodySmall, color = MaterialTheme.colorScheme.onSurfaceVariant)
                        }
                    }
                }
                branch.sessions.forEach { session ->
                    item(key = "branch/${branch.projectId}/${branch.name}/${session.id}", contentType = "session") {
                        SessionRow(session, branch.name, session.channel?.let(channels::get), selected = selected == session.id, now = now, onOpen = onOpen, showProvider = providers > 1)
                    }
                }
            }
        }
    }
}

private data class Branch(val projectId: String, val project: String, val name: String, val sessions: List<Session>)

/**
 * Each linked worktree some session or agent works in, by project and
 * branch, in the sidebar's order. Only a project's sessions have one.
 */
private fun branches(tree: AgentsTree): List<Branch> = tree.projects.flatMap { project ->
    (project.channels.flatMap { it.entries } + project.loose)
        .flatMap { listOf(it.session) + it.agents }
        .mapNotNull { session -> session.worktree?.let { it to session } }
        .groupBy({ it.first }, { it.second })
        .map { (name, members) -> Branch(project.id, project.name, name, members.sortedWith(AgentsTree.SessionOrder)) }
}

private val Session.waiting: Boolean get() = activity == Activity.Waiting && !exited

/**
 * A session's row: its state's mark, its name, and beneath it only what the
 * mark doesn't say: what it asks while waiting, else a problem it reports.
 * The rest (its state in words, provider, a terminal's) is in its
 * description.
 */
@Composable
private fun SessionRow(
    session: Session,
    groupWorktree: String?,
    /** The channel it opens in, if any. */
    channel: String?,
    selected: Boolean,
    now: Long,
    onOpen: (String) -> Unit,
    showProvider: Boolean = false,
) {
    val status = LocalStatusColors.current
    val terminal = session.surface == SessionSurface.Terminal
    val openable = opensOnPhone(session)
    val waiting = session.waiting
    val name = sessionName(session)
    val failure = session.failure?.takeIf { it.isNotBlank() && !waiting && session.activity != Activity.Working }
    val provider = name.besideIt(session.providerLabel)
    val detail = listOfNotNull(
        when {
            waiting -> askText(session)
            failure != null -> failure
            else -> null
        },
        provider?.takeIf { showProvider },
    ).joinToString(" · ").ifBlank { null }
    val spoken = listOfNotNull(
        name.text,
        stateText(session),
        session.request?.summary?.takeIf { waiting && it.isNotBlank() },
        provider,
        if (terminal) "in a terminal" else null,
        "open it on the computer".takeIf { !openable },
        spokenAge(session.activeAt, now)?.let { "active $it" },
        // Read even while the row shows what it asks instead.
        session.failure?.takeIf { it.isNotBlank() }?.let { "problem: $it" },
    )
    // A session working elsewhere than its channel says where.
    val worktree = when (val own = session.worktree) {
        null -> if (groupWorktree != null && session.projectId != null) "main checkout" else null
        groupWorktree -> null
        else -> own
    }

    Row(
        Modifier
            .fillMaxWidth()
            .then(returnFocusTo(session.id))
            .then(if (openable) Modifier.clickable(onClickLabel = openLabel(channel)) { onOpen(session.id) } else Modifier)
            // One description for the row, title first: a merged child's own
            // description would be read in place of the title.
            .clearAndSetSemantics {
                contentDescription = (listOf(spoken.first()) + listOfNotNull(worktree?.let { "worktree $it" }) + spoken.drop(1)).joinToString(", ")
                this.selected = selected
            }
            .background(if (selected) MaterialTheme.colorScheme.secondaryContainer else MaterialTheme.colorScheme.surface)
            .heightIn(min = 48.dp)
            .clearOfSides()
            .padding(start = 16.dp, end = 16.dp, top = 6.dp, bottom = 6.dp),
        verticalAlignment = Alignment.CenterVertically,
    ) {
        StateMark(session)
        Spacer(Modifier.width(12.dp))
        Column(Modifier.weight(1f)) {
            Row(verticalAlignment = Alignment.CenterVertically, horizontalArrangement = Arrangement.spacedBy(8.dp)) {
                Text(
                    name.text,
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

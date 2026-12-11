package dev.cagents.mobile.android.ui

import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.PaddingValues
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.Spacer
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.size
import androidx.compose.foundation.layout.width
import androidx.compose.foundation.lazy.LazyColumn
import androidx.compose.material.icons.Icons
import androidx.compose.material.icons.automirrored.outlined.CallSplit
import androidx.compose.material3.Icon
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.SnackbarHostState
import androidx.compose.material3.Text
import androidx.compose.runtime.Composable
import androidx.compose.runtime.getValue
import androidx.compose.runtime.remember
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.semantics.heading
import androidx.compose.ui.semantics.semantics
import androidx.compose.ui.text.style.TextOverflow
import androidx.compose.ui.unit.dp
import androidx.lifecycle.compose.collectAsStateWithLifecycle
import dev.cagents.mobile.client.AgentsTree
import dev.cagents.mobile.protocol.Session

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
                        modifier = Modifier.padding(horizontal = 16.dp, vertical = 24.dp),
                    )
                }
            }
            branches.forEach { branch ->
                item(key = "branch/${branch.projectId}/${branch.name}", contentType = "branch") {
                    Row(
                        Modifier
                            .fillMaxWidth()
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
                        SessionRow(session, branch.name, selected = selected == session.id, now = now, onOpen = onOpen, showProvider = providers > 1)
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

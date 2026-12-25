package dev.cagents.mobile.android.ui

import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.Spacer
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.heightIn
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.size
import androidx.compose.foundation.layout.width
import androidx.compose.foundation.lazy.LazyListScope
import androidx.compose.material.icons.Icons
import androidx.compose.material.icons.outlined.CloudOff
import androidx.compose.material3.CircularProgressIndicator
import androidx.compose.material3.Icon
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.Text
import androidx.compose.material3.TextButton
import androidx.compose.runtime.Composable
import androidx.compose.runtime.CompositionLocalProvider
import androidx.compose.runtime.compositionLocalOf
import androidx.compose.runtime.getValue
import androidx.compose.runtime.remember
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.semantics.contentDescription
import androidx.compose.ui.semantics.semantics
import androidx.compose.ui.unit.dp
import androidx.lifecycle.compose.collectAsStateWithLifecycle
import dev.cagents.mobile.client.ConnectFailure
import dev.cagents.mobile.client.ConnectionState

/** One of the person's computers, and how it stands, for the lists of all of them. */
internal class OnComputer(val vm: MainViewModel, val standing: Standing) {
    val id: String get() = standing.id
    val name: String get() = standing.name
    val link: Link get() = standing.link
}

/** Every computer on the phone, in the order they were added. */
@Composable
internal fun everyComputer(app: AppViewModel): List<OnComputer> {
    val computers by app.computers.collectAsStateWithLifecycle()
    val standings by app.standings.collectAsStateWithLifecycle()
    return remember(computers, standings) {
        standings.mapNotNull { standing -> computers.firstOrNull { it.id == standing.id }?.let { OnComputer(it, standing) } }
    }
}

/** The projects that several computers have, by [projectKey]: only of these must it be said which computer's one is. */
val LocalRepeatedProjects = compositionLocalOf { emptySet<String>() }

/** What makes a project the same on two computers, as far as the person can tell: its name. */
internal fun projectKey(name: String): String = name.trim().lowercase()

/** The [projectKey]s in more than one of [computers], each given by its projects' names. */
internal fun repeatedProjects(computers: List<List<String>>): Set<String> =
    computers.flatMap { names -> names.map(::projectKey).distinct() }.groupingBy { it }.eachCount().filter { it.key.isNotEmpty() && it.value > 1 }.keys

/** The computer's name where [project] leaves open which computer's it is: another has one of that name, or it is null, outside every project. */
@Composable
internal fun MainViewModel.tellingApart(project: String?): String? {
    val among by among.collectAsStateWithLifecycle()
    return among?.takeIf { project.isNullOrBlank() || projectKey(project) in LocalRepeatedProjects.current }
}

/** [all] in their order, but each beside the first of its [name], for the same project of two computers to be found together. */
internal fun <T> besideNamesakes(all: List<T>, name: (T) -> String): List<T> = all.groupBy { projectKey(name(it)) }.values.flatten()

/** What [content] shows is of [on]: whether it is current, and by that computer's clock. */
@Composable
internal fun Of(on: OnComputer, content: @Composable () -> Unit) =
    CompositionLocalProvider(LocalLive provides on.link.live, LocalClockAhead provides on.link.clockAhead, content = content)

/**
 * With several computers, a line for each that has nothing here yet or can't
 * be reached. The phone being offline is no computer's doing, and is said
 * once above the list.
 */
internal fun LazyListScope.unreached(all: List<OnComputer>, onComputer: (String) -> Unit, several: Boolean = all.size > 1) {
    if (!several) return
    all.forEach { on ->
        when {
            on.standing.away -> if (on.link.connection != ConnectionState.Offline) {
                item(key = "away/${on.id}", contentType = "away") { Away(on, onComputer) }
            }
            !on.link.loaded -> item(key = "connecting/${on.id}", contentType = "connecting") { Connecting(on.name) }
        }
    }
}

/** Whether no computer is connected, and nothing else on the screen says so of each: there is only one, or the phone is offline. */
internal fun notConnected(all: List<OnComputer>): Boolean =
    all.isNotEmpty() && all.all { it.standing.away } && (all.size == 1 || all.all { it.link.connection == ConnectionState.Offline })

/** In place of a list there is nothing to show of: [then] says when there will be. */
@Composable
internal fun NotConnected(then: String, modifier: Modifier = Modifier) = EmptyState(Icons.Outlined.CloudOff, "Not connected", then, modifier.clearOfSides())

/** [name] is being reached for the first time since the app opened. */
@Composable
internal fun Connecting(name: String) {
    Row(
        Modifier.fillMaxWidth().clearOfSides().padding(horizontal = 16.dp).heightIn(min = 48.dp),
        verticalAlignment = Alignment.CenterVertically,
    ) {
        CircularProgressIndicator(Modifier.size(18.dp), strokeWidth = 2.dp)
        Spacer(Modifier.width(18.dp))
        Text("Connecting to $name…", style = MaterialTheme.typography.bodyMedium, color = MaterialTheme.colorScheme.onSurfaceVariant)
    }
}

/** Says that a computer can't be reached, how old what is known of it is, and what the person can do about it. */
@Composable
internal fun Away(on: OnComputer, onComputer: (String) -> Unit) {
    val link = on.link
    val failure = (link.connection as? ConnectionState.NeedsAction)?.failure
    val (action, act) = when (failure) {
        is ConnectFailure.UnknownHostKey, is ConnectFailure.HostKeyChanged -> "Review" to on.vm::reviewHostKey
        is ConnectFailure.Unauthorized -> "Settings" to { onComputer(on.id) }
        else -> "Try again" to on.vm::retryNow
    }
    Row(
        Modifier.fillMaxWidth().clearOfSides().padding(start = 16.dp, end = 4.dp).heightIn(min = 48.dp),
        verticalAlignment = Alignment.CenterVertically,
    ) {
        Icon(Icons.Outlined.CloudOff, null, Modifier.size(20.dp), tint = MaterialTheme.colorScheme.onSurfaceVariant)
        Spacer(Modifier.width(16.dp))
        Text(
            listOfNotNull(
                if (failure != null) "Can’t connect to ${on.name}. ${failure.message}" else "${on.name} can’t be reached",
                link.lastHeard?.let { "last heard from ${ageOf(it)}" },
            ).joinToString(" · "),
            style = MaterialTheme.typography.bodyMedium,
            color = MaterialTheme.colorScheme.onSurfaceVariant,
            modifier = Modifier.weight(1f).padding(vertical = 6.dp),
        )
        TextButton(onClick = act, modifier = Modifier.heightIn(min = 48.dp).semantics { contentDescription = "$action: ${on.name}" }) { Text(action) }
    }
}

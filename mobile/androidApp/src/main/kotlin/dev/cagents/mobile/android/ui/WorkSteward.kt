package dev.cagents.mobile.android.ui

import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.BoxWithConstraints
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.heightIn
import androidx.compose.foundation.layout.padding
import androidx.compose.material3.FilledTonalButton
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.Text
import androidx.compose.material3.TextButton
import androidx.compose.runtime.Composable
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.platform.LocalDensity
import androidx.compose.ui.unit.dp
import dev.cagents.mobile.protocol.Call
import dev.cagents.mobile.protocol.StewardState
import dev.cagents.mobile.protocol.Stewarding
import kotlinx.coroutines.CancellationException
import kotlinx.coroutines.CoroutineScope
import kotlinx.coroutines.Job
import kotlinx.coroutines.launch
import kotlin.time.Duration.Companion.seconds

/** How often a page asks how work that is in the queue stands there: nothing says when that changes. */
internal val STEWARD_READ_EVERY = 20.seconds

/** Whether how it stands changes by itself: it waits its turn or is worked on. */
internal val Stewarding.moves: Boolean
    get() = state == StewardState.Queued || state == StewardState.Running || state == StewardState.NeedsYou

/** How the work [item] stands in the computer's steward queue, and the person's changes to that. */
internal class WorkStewarding(
    private val item: String,
    private val scope: CoroutineScope,
    private val ask: suspend (Call) -> Stewarding,
    private val explain: (Exception) -> String,
    private val tell: (String) -> Unit,
) {
    /** As last read; null until it was. */
    var said: Stewarding? by mutableStateOf(null)
        private set

    /** A change is on its way. */
    var changing by mutableStateOf(false)
        private set

    private var reading: Job? = null

    fun read() {
        // A change under way answers with how it stands after it.
        if (changing) return
        reading?.cancel()
        reading = scope.launch {
            try {
                said = ask(Call.ReadStewarding(item))
            } catch (e: CancellationException) {
                throw e
            } catch (_: Exception) {
                // Read again with the next change or look; a change asked for meanwhile says what is wrong.
            }
        }
    }

    fun mark() = change(Call.StewardWork(item)) { it.text }

    fun remove() = change(Call.UnstewardWork(item)) { "Taken off the queue" }

    private fun change(call: Call, done: (Stewarding) -> String) {
        if (changing) return
        changing = true
        // What it read before the change mustn't show after it.
        reading?.cancel()
        scope.launch {
            val failure = try {
                val now = ask(call)
                said = now
                tell(done(now))
                null
            } catch (e: CancellationException) {
                throw e
            } catch (e: Exception) {
                e
            } finally {
                changing = false
            }
            if (failure != null) {
                tell(explain(failure))
                read()
            }
        }
    }
}

/** Queues the work for an automation in one tap; how it stands shows on the page from then on. */
@Composable
internal fun StewardButton(steward: WorkStewarding, enabled: Boolean, modifier: Modifier = Modifier) {
    FilledTonalButton(onClick = steward::mark, enabled = enabled && !steward.changing, modifier = modifier.heightIn(min = 48.dp)) {
        Text("Steward", maxLines = 1)
    }
}

/** The width, at the usual text size, from which a button fits beside words without cutting them off or squeezing them. */
private val BESIDE = 312.dp

/** The [message] bar with the [steward] button beside it, or beneath it where the bar's words would be cut off. */
@Composable
internal fun MessageAndSteward(message: (@Composable (Modifier) -> Unit)?, steward: (@Composable (Modifier) -> Unit)?, modifier: Modifier = Modifier) {
    BoxWithConstraints(modifier.fillMaxWidth()) {
        if (message != null && steward != null && maxWidth >= BESIDE * LocalDensity.current.fontScale) {
            Row(horizontalArrangement = Arrangement.spacedBy(8.dp), verticalAlignment = Alignment.CenterVertically) {
                message(Modifier.weight(1f))
                steward(Modifier)
            }
        } else {
            Column(verticalArrangement = Arrangement.spacedBy(8.dp)) {
                message?.invoke(Modifier.fillMaxWidth())
                steward?.invoke(Modifier.fillMaxWidth())
            }
        }
    }
}

/** How the work stands in the queue, in the computer's words, and taking it off while it only waits there. */
@Composable
internal fun StewardRow(said: Stewarding, enabled: Boolean, onRemove: () -> Unit) {
    val quiet = MaterialTheme.colorScheme.onSurfaceVariant
    val words: @Composable (Modifier) -> Unit = { modifier ->
        Column(modifier.padding(vertical = 4.dp)) {
            Text(
                said.text,
                style = MaterialTheme.typography.bodyMedium,
                color = when (said.state) {
                    StewardState.NeedsYou -> LocalStatusColors.current.attention
                    StewardState.Failed -> MaterialTheme.colorScheme.error
                    else -> MaterialTheme.colorScheme.onSurface
                },
            )
            said.notes.forEach { Text(it, style = MaterialTheme.typography.bodySmall, color = quiet) }
        }
    }
    // One that is finished is in nobody's way there.
    val removes = said.canRemove && !said.canMark
    val remove: @Composable () -> Unit = { TextButton(onRemove, enabled = enabled) { Text("Take off the queue") } }
    BoxWithConstraints(Modifier.fillMaxWidth().clearOfSides().padding(start = 16.dp, end = 8.dp, top = 4.dp, bottom = 4.dp)) {
        if (removes && maxWidth >= BESIDE * LocalDensity.current.fontScale) {
            Row(verticalAlignment = Alignment.CenterVertically) {
                words(Modifier.weight(1f))
                remove()
            }
        } else {
            Column {
                words(Modifier.fillMaxWidth())
                if (removes) Box(Modifier.align(Alignment.End)) { remove() }
            }
        }
    }
}

package dev.cagents.mobile.android.ui

import androidx.compose.foundation.clickable
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.PaddingValues
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.heightIn
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.lazy.LazyColumn
import androidx.compose.foundation.lazy.items
import androidx.compose.foundation.lazy.rememberLazyListState
import androidx.compose.foundation.shape.RoundedCornerShape
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.Surface
import androidx.compose.material3.Text
import androidx.compose.runtime.Composable
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.ui.Modifier
import androidx.compose.ui.geometry.Offset
import androidx.compose.ui.input.nestedscroll.NestedScrollConnection
import androidx.compose.ui.input.nestedscroll.NestedScrollSource
import androidx.compose.ui.layout.Layout
import androidx.compose.ui.semantics.LiveRegionMode
import androidx.compose.ui.semantics.contentDescription
import androidx.compose.ui.semantics.liveRegion
import androidx.compose.ui.semantics.semantics
import androidx.compose.ui.text.TextRange
import androidx.compose.ui.text.font.FontWeight
import androidx.compose.ui.text.input.TextFieldValue
import androidx.compose.ui.text.style.TextOverflow
import androidx.compose.ui.unit.Velocity
import androidx.compose.ui.unit.dp
import dev.cagents.mobile.client.Suggestion

/** Why a message that is a command waits while photos or files are with it. */
internal const val COMMAND_TAKES_NO_FILES = "Commands can't take photos or files. Remove them to send."

/**
 * The commands and skills [offered] over the message box while one is typed,
 * as the desktop's composer lists them; [onChoose] takes what the message is
 * with the one chosen. Skills say so where commands are listed with them.
 */
@Composable
internal fun SuggestionList(offered: List<Suggestion>, modifier: Modifier = Modifier, onChoose: (TextFieldValue) -> Unit) {
    val mixed = offered.any { it.skill } && offered.any { !it.skill }
    val list = rememberLazyListState()
    // Typed further, the best match is the first again.
    LaunchedEffect(offered) { list.scrollToItem(0) }
    Surface(
        color = MaterialTheme.colorScheme.surfaceContainerHigh,
        shape = RoundedCornerShape(16.dp),
        // Nothing else tells a screen reader, whose person is in the box below, that the list has come or changed.
        modifier = modifier.fillMaxWidth().semantics {
            contentDescription = countOf(offered)
            liveRegion = LiveRegionMode.Polite
        },
    ) {
        LazyColumn(Modifier.heightIn(max = 240.dp), list, contentPadding = PaddingValues(vertical = 4.dp)) {
            items(offered) { suggestion ->
                Column(
                    Modifier
                        .fillMaxWidth()
                        .clickable(onClickLabel = if (suggestion.skill) "Use skill" else "Use command") {
                            onChoose(TextFieldValue(suggestion.insert, TextRange(suggestion.insert.length)))
                        }
                        .heightIn(min = 48.dp)
                        .padding(horizontal = 16.dp, vertical = 8.dp),
                ) {
                    Row {
                        Text(
                            suggestion.label,
                            Modifier.weight(1f).alignByBaseline(),
                            style = MaterialTheme.typography.bodyMedium,
                            fontWeight = FontWeight.Medium,
                        )
                        if (mixed && suggestion.skill) {
                            Text(
                                "Skill",
                                Modifier.padding(start = 8.dp).alignByBaseline(),
                                style = MaterialTheme.typography.labelSmall,
                                color = MaterialTheme.colorScheme.onSurfaceVariant,
                            )
                        }
                    }
                    if (suggestion.description.isNotBlank()) {
                        Text(
                            suggestion.description,
                            style = MaterialTheme.typography.bodySmall,
                            color = MaterialTheme.colorScheme.onSurfaceVariant,
                            maxLines = 2,
                            overflow = TextOverflow.Ellipsis,
                        )
                    }
                }
            }
        }
    }
}

/** What a screen reader says as the list comes and as typing narrows it. */
internal fun countOf(offered: List<Suggestion>): String {
    val skills = offered.count { it.skill }
    fun some(count: Int, one: String) = if (count == 1) "1 $one" else "$count ${one}s"
    return when (skills) {
        0 -> some(offered.size, "command")
        offered.size -> some(skills, "skill")
        else -> "${some(offered.size - skills, "command")} and ${some(skills, "skill")}"
    }
}

/**
 * Keeps to a list in a sheet what scrolling or a fling has left at its end,
 * which would otherwise drag the sheet, and close it.
 */
internal object KeepsScrolling : NestedScrollConnection {
    override fun onPostScroll(consumed: Offset, available: Offset, source: NestedScrollSource) = available
    override suspend fun onPostFling(consumed: Velocity, available: Velocity) = available
}

/**
 * [above], a [list] while there is one, and the [box] under both, which stays
 * whole over the keyboard. Where they don't all fit, both scroll in what
 * [listRoom] gives them. [aboveHeight] is how high all of [above] is.
 */
@Composable
internal fun OverMessageBox(
    aboveHeight: () -> Int,
    modifier: Modifier = Modifier,
    above: @Composable () -> Unit,
    list: @Composable () -> Unit,
    box: @Composable () -> Unit,
) {
    Layout(listOf(above, list, box), modifier) { (abovePart, listPart, boxPart), constraints ->
        val loose = constraints.copy(minHeight = 0)
        val under = boxPart.map { it.measure(loose) }
        val room = (constraints.maxHeight - under.sumOf { it.height }).coerceAtLeast(0)
        val wanted = aboveHeight()
        val middle = listPart.map { it.measure(loose.copy(maxHeight = listRoom(room, wanted, FEW_ROWS.roundToPx()))) }
        // Less than a line of it would only look broken.
        val left = (room - middle.sumOf { it.height }).takeIf { middle.isEmpty() || it >= minOf(wanted, 48.dp.roundToPx()) } ?: 0
        val top = abovePart.map { it.measure(loose.copy(maxHeight = left)) }
        val all = top + middle + under
        layout(constraints.maxWidth, all.sumOf { it.height }.coerceIn(constraints.minHeight, constraints.maxHeight)) {
            var y = 0
            all.forEach {
                it.placeRelative(0, y)
                y += it.height
            }
        }
    }
}

/** Two rows of a [SuggestionList] and a glimpse of the next, which says that there is more. */
private val FEW_ROWS = 132.dp

/**
 * How much of [room] a list may have under what is [above] high in full: what
 * that doesn't need, and at least half. Where neither shows [few] rows, as on
 * a small phone with its keyboard up, it may have all of it while it is open.
 */
internal fun listRoom(room: Int, above: Int, few: Int): Int = maxOf(room - above, room / 2).takeIf { it >= few } ?: room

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
import androidx.compose.ui.text.TextRange
import androidx.compose.ui.text.font.FontWeight
import androidx.compose.ui.text.input.TextFieldValue
import androidx.compose.ui.text.style.TextOverflow
import androidx.compose.ui.unit.dp
import dev.cagents.mobile.client.Suggestion

/** Why a message that is a command waits while photos or files are with it. */
internal const val COMMAND_TAKES_NO_FILES = "Send photos and files with a message, not a command."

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
        modifier = modifier.fillMaxWidth(),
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
